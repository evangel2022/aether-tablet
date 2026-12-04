//! P1-7B: the commands the settings screen is allowed to call.
//!
//! # The capability boundary
//!
//! Before this file the renderer had **no** Tauri commands at all: the capability
//! set was window control only, and every product fact travelled over loopback
//! HTTP under the Host's own authentication. Adding provider configuration could
//! have been done by widening the HTTP API instead, and that would have been worse:
//! the key would then travel from a page to a socket rather than staying inside
//! one process.
//!
//! So the four commands below exist, and nothing else does. Each is a *file
//! operation on a path the shell chooses*, never a "write this path" primitive:
//! the destination comes from the app's own data directory, so the renderer cannot
//! name a file. The key itself is the one value that crosses, it crosses exactly
//! once (on save), and it comes back only as a boolean.
//!
//! # What each command returns
//!
//! Nothing in these responses can contain a secret. `ProviderStatus` has a
//! `has_api_key` boolean and no field able to hold the key, which is what makes
//! "the settings screen shows the key is set" possible without ever handing it
//! back.

use serde::{Deserialize, Serialize};

use crate::credentials::CredentialStore;
use crate::settings_store::{self, ProviderConfig, SettingsStore};

/// What the settings screen is allowed to see about the current state.
///
/// Deliberately has no field that could carry the key: the shell knows whether one
/// is stored, and that boolean is the whole truth a UI needs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    /// `openai` | `deepseek` | `ollama`, or empty when unconfigured.
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    /// Whether an API key is stored for this data directory.
    pub has_api_key: bool,
    /// Whether this provider needs a key at all (Ollama does not).
    pub requires_api_key: bool,
    /// Whether every field is present.
    pub complete: bool,
    /// The last problem, if the stored configuration is not usable.
    pub problem: Option<String>,
}

/// The provider selection as the renderer sends it.
///
/// A struct rather than positional arguments so the frontend and the shell agree
/// on names, and so a future field cannot silently shift the others.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfigInput {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
}

impl ProviderConfigInput {
    fn into_config(self) -> ProviderConfig {
        let mut config = ProviderConfig {
            provider: self.provider,
            model: self.model,
            endpoint: self.endpoint,
        };
        config.normalise();
        config
    }
}

/// Where the shell keeps its files. Cloned into each command.
#[derive(Debug, Clone)]
pub struct SettingsPaths {
    pub data_dir: std::path::PathBuf,
}

impl SettingsPaths {
    fn config(&self) -> SettingsStore {
        SettingsStore::in_data_dir(&self.data_dir)
    }

    fn credentials(&self) -> CredentialStore {
        CredentialStore::in_data_dir(&self.data_dir)
    }
}

/// Build the status the settings screen renders.
#[must_use]
pub fn status_of(paths: &SettingsPaths) -> ProviderStatus {
    let config = paths.config().load();
    let has_api_key = paths.credentials().exists();
    let requires_api_key = settings_store::needs_api_key(&config.provider);
    ProviderStatus {
        complete: config.is_complete(),
        problem: config.validation_error(),
        requires_api_key,
        has_api_key,
        provider: config.provider,
        model: config.model,
        endpoint: config.endpoint,
    }
}

/* -------------------------------------------------------------------------- */
/*  Command bodies                                                            */
/* -------------------------------------------------------------------------- */
//
// Separated from the `#[tauri::command]` wrappers so they can be tested without a
// running Tauri app: a unit test can call `save_config` and inspect real files.

/// Write the non-secret selection.
pub fn save_config(
    paths: &SettingsPaths,
    input: ProviderConfigInput,
) -> Result<ProviderStatus, String> {
    let config = input.into_config();
    if let Some(problem) = config.validation_error() {
        return Err(problem);
    }
    paths.config().save(&config)?;
    Ok(status_of(paths))
}

/// Protect and store an API key.
pub fn save_api_key(paths: &SettingsPaths, key: String) -> Result<ProviderStatus, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("the API key is empty".to_owned());
    }
    paths
        .credentials()
        .store(trimmed)
        .map_err(|error| error.to_string())?;
    Ok(status_of(paths))
}

/// Forget the stored key.
pub fn clear_api_key(paths: &SettingsPaths) -> Result<ProviderStatus, String> {
    paths
        .credentials()
        .clear()
        .map_err(|error| error.to_string())?;
    Ok(status_of(paths))
}

/// The environment the Host needs, as `(name, value)` pairs.
///
/// `None` when nothing is configured, which is what keeps the Host on its own
/// deterministic default instead of starting with an empty provider.
///
/// The API key is **not** here. It is read from `credentials.bin` by the Host
/// itself through DPAPI; a key on a command line would be visible to every process
/// on the machine.
#[must_use]
pub fn host_environment(paths: &SettingsPaths) -> Option<Vec<(String, String)>> {
    let config = paths.config().load();
    if config.validation_error().is_some() {
        return None;
    }
    Some(vec![
        ("AETHER_LLM_PROVIDER".to_owned(), config.provider),
        ("AETHER_LLM_MODEL".to_owned(), config.model),
        ("AETHER_LLM_ENDPOINT".to_owned(), config.endpoint),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(label: &str) -> SettingsPaths {
        let dir = std::env::temp_dir().join(format!(
            "aether-cmd-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        SettingsPaths { data_dir: dir }
    }

    fn input(provider: &str, model: &str, endpoint: &str) -> ProviderConfigInput {
        ProviderConfigInput {
            provider: provider.to_owned(),
            model: model.to_owned(),
            endpoint: endpoint.to_owned(),
        }
    }

    #[test]
    fn a_fresh_install_reports_nothing_configured() {
        let p = paths("fresh");
        let status = status_of(&p);
        assert!(!status.complete);
        assert!(!status.has_api_key);
        assert_eq!(status.provider, "");
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn saving_a_config_is_visible_in_the_next_status() {
        let p = paths("save");
        let status = save_config(&p, input("deepseek", "deepseek-chat", "https://api.deepseek.com"))
            .expect("save");
        assert!(status.complete);
        assert_eq!(status.provider, "deepseek");
        assert!(status.requires_api_key);
        assert!(!status.has_api_key, "a key was not part of this call");
        assert_eq!(status.problem, None);
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn an_invalid_config_is_refused_and_nothing_is_written() {
        let p = paths("invalid");
        assert!(save_config(&p, input("nope", "m", "https://example.com")).is_err());
        assert!(!p.config().exists(), "a refused save must not create the file");
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn a_saved_key_reports_present_but_never_comes_back() {
        let p = paths("key");
        save_config(&p, input("openai", "gpt-4o-mini", "https://api.openai.com")).expect("config");
        let status = save_api_key(&p, "sk-test-not-real".to_owned()).expect("key");
        assert!(status.has_api_key);
        // The status type has no field to carry the key; this is a compile-time
        // property, asserted here by checking the serialised form.
        let json = serde_json::to_string(&status).expect("serialise");
        assert!(!json.contains("sk-test-not-real"), "key leaked: {json}");
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn an_empty_key_is_refused() {
        let p = paths("emptykey");
        assert!(save_api_key(&p, "   ".to_owned()).is_err());
        assert!(!p.credentials().exists());
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn clearing_a_key_reports_absent() {
        let p = paths("clear");
        save_config(&p, input("openai", "m", "https://api.openai.com")).expect("config");
        save_api_key(&p, "sk-x".to_owned()).expect("key");
        let status = clear_api_key(&p).expect("clear");
        assert!(!status.has_api_key);
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn the_host_environment_names_what_was_configured() {
        let p = paths("env");
        save_config(
            &p,
            input("deepseek", "deepseek-chat", "https://api.deepseek.com/chat/completions"),
        )
        .expect("config");
        let env = host_environment(&p).expect("configured");
        let map: std::collections::HashMap<_, _> = env.into_iter().collect();
        assert_eq!(map["AETHER_LLM_PROVIDER"], "deepseek");
        assert_eq!(map["AETHER_LLM_MODEL"], "deepseek-chat");
        // The suffix was stripped, so the Host appends its own path exactly once.
        assert_eq!(map["AETHER_LLM_ENDPOINT"], "https://api.deepseek.com");
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn an_unconfigured_host_gets_no_environment() {
        let p = paths("noenv");
        assert!(host_environment(&p).is_none());
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn the_host_environment_never_carries_the_key() {
        let p = paths("envkey");
        save_config(&p, input("openai", "m", "https://api.openai.com")).expect("config");
        save_api_key(&p, "sk-must-not-appear".to_owned()).expect("key");
        let env = host_environment(&p).expect("configured");
        for (name, value) in &env {
            assert_ne!(name, "AETHER_LLM_API_KEY", "no key variable is set");
            assert!(
                !value.contains("sk-must-not-appear"),
                "a key reached the environment: {name}"
            );
        }
        let _ = std::fs::remove_dir_all(&p.data_dir);
    }
}
