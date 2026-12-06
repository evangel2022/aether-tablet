//! P1-7B: the provider configuration the desktop shell owns.
//!
//! # Two files, on purpose
//!
//! The *selection* -- which provider, which model, which endpoint -- is not a
//! secret. It goes in `provider.json`, readable by the user, diffable, and easy to
//! support. The *key* is a secret and goes in `credentials.bin` under DPAPI (see
//! `credentials`).
//!
//! Keeping them apart is what makes the other rules possible: a settings screen can
//! show the model name without ever touching the key, a support request can include
//! the config file without redacting anything, and a failed key write cannot leave
//! a half-configured provider.
//!
//! # What this file never contains
//!
//! No key, no token, no header. The struct below has no field that could hold one,
//! so no amount of careless serialisation can leak a secret into it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of the non-secret provider selection.
pub const CONFIG_FILE_NAME: &str = "provider.json";

/// The provider tokens the Host understands.
///
/// Mirrors `aether_llm::ProviderId::parse`. Kept as a list rather than a free-form
/// string so the settings screen can offer exactly the accepted values: a typo in
/// this field used to mean "no provider configured", which reads as "the app is
/// broken" rather than "that name is wrong".
pub const KNOWN_PROVIDERS: &[&str] = &["openai", "deepseek", "ollama"];

/// Whether a provider token is one the Host will accept.
#[must_use]
pub fn is_known_provider(token: &str) -> bool {
    KNOWN_PROVIDERS.contains(&token.trim().to_ascii_lowercase().as_str())
}

/// Whether this provider needs an API key.
///
/// Ollama runs on the machine, so it has no credential to present.
#[must_use]
pub fn needs_api_key(token: &str) -> bool {
    token.trim().to_ascii_lowercase() != "ollama"
}

/// The non-secret half of the provider configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderConfig {
    /// `openai` | `deepseek` | `ollama`, or empty when nothing is configured.
    pub provider: String,
    pub model: String,
    pub endpoint: String,
}

impl ProviderConfig {
    /// Whether all three fields are present.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.provider.trim().is_empty()
            && !self.model.trim().is_empty()
            && !self.endpoint.trim().is_empty()
    }

    /// Trim and normalise in place.
    ///
    /// The endpoint loses any trailing slash and any `/chat/completions` suffix:
    /// the Host appends the provider's own path, so a value that already carries it
    /// would produce `/chat/completions/chat/completions`. That mistake is easy to
    /// make by hand and produces a `provider_error` whose message does not mention
    /// the URL, so it is corrected here where it can be seen.
    pub fn normalise(&mut self) {
        self.provider = self.provider.trim().to_ascii_lowercase();
        self.model = self.model.trim().to_owned();
        let mut endpoint = self.endpoint.trim().trim_end_matches('/').to_owned();
        for suffix in ["/chat/completions", "/api/chat"] {
            if let Some(stripped) = endpoint.strip_suffix(suffix) {
                endpoint = stripped.trim_end_matches('/').to_owned();
            }
        }
        self.endpoint = endpoint;
    }

    /// Why this configuration is not usable, if it is not.
    #[must_use]
    pub fn validation_error(&self) -> Option<String> {
        if self.provider.trim().is_empty() {
            return Some("choose a provider".to_owned());
        }
        if !is_known_provider(&self.provider) {
            return Some(format!(
                "unknown provider {:?}; expected one of {}",
                self.provider,
                KNOWN_PROVIDERS.join(", ")
            ));
        }
        if self.model.trim().is_empty() {
            return Some("enter a model name".to_owned());
        }
        if self.endpoint.trim().is_empty() {
            return Some("enter an endpoint".to_owned());
        }
        // A cloud provider must be https: sending a bearer token over plaintext to
        // a remote host is the one configuration this application will not accept.
        let endpoint = self.endpoint.trim();
        if !needs_api_key(&self.provider) {
            // A local Ollama endpoint may be http on loopback.
            let local = endpoint.starts_with("http://127.0.0.1")
                || endpoint.starts_with("http://localhost");
            if !local && !endpoint.starts_with("https://") {
                return Some("a remote endpoint must use https".to_owned());
            }
            return None;
        }
        if !endpoint.starts_with("https://") {
            return Some("the endpoint must start with https://".to_owned());
        }
        None
    }
}

/// The provider configuration file.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// The store inside `data_root`.
    #[must_use]
    pub fn in_data_dir(data_root: &Path) -> Self {
        Self {
            path: data_root.join(CONFIG_FILE_NAME),
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a configuration file is present.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// Read the configuration.
    ///
    /// A missing or unreadable file yields the default (nothing configured) rather
    /// than an error: the settings screen has to render even when the file is
    /// absent on first run, and "not configured" is the honest state.
    #[must_use]
    pub fn load(&self) -> ProviderConfig {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return ProviderConfig::default();
        };
        parse(&text).unwrap_or_default()
    }

    /// Write the configuration atomically.
    pub fn save(&self, config: &ProviderConfig) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create data dir: {error}"))?;
        }
        let body = format!(
            "{{\n  \"provider\": {},\n  \"model\": {},\n  \"endpoint\": {}\n}}\n",
            quote(&config.provider),
            quote(&config.model),
            quote(&config.endpoint),
        );
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, body).map_err(|error| format!("cannot write config: {error}"))?;
        std::fs::rename(&temp, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("cannot install config: {error}")
        })?;
        Ok(())
    }
}

/// Minimal JSON string escaping for the three fields this file holds.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parse the three fields out of the config document.
///
/// A hand-rolled reader rather than a JSON dependency: the file has exactly three
/// string fields, the shell's Cargo manifest is kept minimal on purpose, and a
/// permissive parser that only looks for those three keys cannot be confused by
/// anything else in the document.
fn parse(text: &str) -> Option<ProviderConfig> {
    Some(ProviderConfig {
        provider: field(text, "provider")?,
        model: field(text, "model")?,
        endpoint: field(text, "endpoint")?,
    })
}

/// Read one string field, tolerating unknown neighbours.
fn field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let mut chars = rest.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => return None,
                other => out.push(other),
            }
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aether-settings-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_saved_config_round_trips() {
        let dir = temp_dir("roundtrip");
        let store = SettingsStore::in_data_dir(&dir);
        let config = ProviderConfig {
            provider: "deepseek".to_owned(),
            model: "deepseek-chat".to_owned(),
            endpoint: "https://api.deepseek.com".to_owned(),
        };
        store.save(&config).expect("save");
        assert!(store.exists());
        assert_eq!(store.load(), config);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_loads_as_unconfigured() {
        let dir = temp_dir("missing");
        let store = SettingsStore::in_data_dir(&dir);
        assert_eq!(store.load(), ProviderConfig::default());
        assert!(!store.load().is_complete());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_config_file_holds_no_secret_field() {
        // Structural guarantee, not a runtime check: if this file ever grew a key
        // field the struct would have to change, and this test names the fields
        // that are allowed to exist.
        let dir = temp_dir("fields");
        let store = SettingsStore::in_data_dir(&dir);
        store
            .save(&ProviderConfig {
                provider: "openai".to_owned(),
                model: "gpt-4o-mini".to_owned(),
                endpoint: "https://api.openai.com".to_owned(),
            })
            .expect("save");
        let text = std::fs::read_to_string(store.path()).expect("read");
        assert!(!text.contains("key"), "no key field: {text}");
        assert!(!text.contains("token"), "no token field: {text}");
        assert!(!text.contains("secret"), "no secret field: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_endpoint_loses_a_suffix_the_host_would_duplicate() {
        // The exact misconfiguration that produced `provider_error` with no
        // mention of the URL during P1-6B-5.
        let mut config = ProviderConfig {
            provider: "deepseek".to_owned(),
            model: "deepseek-chat".to_owned(),
            endpoint: "https://api.deepseek.com/chat/completions".to_owned(),
        };
        config.normalise();
        assert_eq!(config.endpoint, "https://api.deepseek.com");
    }

    #[test]
    fn a_trailing_slash_is_removed() {
        let mut config = ProviderConfig {
            provider: "openai".to_owned(),
            model: "m".to_owned(),
            endpoint: "https://api.openai.com/".to_owned(),
        };
        config.normalise();
        assert_eq!(config.endpoint, "https://api.openai.com");
    }

    #[test]
    fn a_cloud_endpoint_must_be_https() {
        let config = ProviderConfig {
            provider: "deepseek".to_owned(),
            model: "deepseek-chat".to_owned(),
            endpoint: "http://api.deepseek.com".to_owned(),
        };
        assert!(config.validation_error().is_some());
    }

    #[test]
    fn a_local_ollama_endpoint_may_be_http() {
        let config = ProviderConfig {
            provider: "ollama".to_owned(),
            model: "llama3".to_owned(),
            endpoint: "http://127.0.0.1:11434".to_owned(),
        };
        assert_eq!(config.validation_error(), None);
    }

    #[test]
    fn an_unknown_provider_is_reported() {
        let config = ProviderConfig {
            provider: "not-a-provider".to_owned(),
            model: "m".to_owned(),
            endpoint: "https://example.com".to_owned(),
        };
        let error = config.validation_error().expect("error");
        assert!(error.contains("unknown provider"), "{error}");
    }

    #[test]
    fn only_ollama_does_without_a_key() {
        assert!(!needs_api_key("ollama"));
        assert!(needs_api_key("openai"));
        assert!(needs_api_key("deepseek"));
    }

    #[test]
    fn a_hostile_string_is_escaped_not_injected() {
        let dir = temp_dir("escape");
        let store = SettingsStore::in_data_dir(&dir);
        let config = ProviderConfig {
            provider: "openai".to_owned(),
            model: "weird\"model\\name".to_owned(),
            endpoint: "https://api.openai.com".to_owned(),
        };
        store.save(&config).expect("save");
        assert_eq!(store.load(), config, "escaped value round-trips");
        let _ = std::fs::remove_dir_all(&dir);
    }
}


/* ------------------------------------------------------------------------- */
/*  UI locale mirror                                                         */
/* ------------------------------------------------------------------------- */

/// File that mirrors the renderer's chosen UI language next to the database.
///
/// # Why a file and not the renderer's storage
///
/// The chosen language lives in the webview's `localStorage`. The startup-failure
/// dialog is shown from Rust, before any window exists, so it cannot read that
/// store. Rather than guess from the Windows system locale -- which is what the
/// previous `LC_ALL`/`LANG` probe did, and which does not follow an in-app choice
/// -- the renderer writes its selection here and the shell reads it.
///
/// This is a *mirror*, not a second source of truth: the renderer's settings
/// remain authoritative, and a missing or unreadable file simply means "no answer
/// yet", which the caller handles with a fallback.
pub const UI_LOCALE_FILE_NAME: &str = "ui-locale.json";

/// The languages the renderer can select.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiLocale {
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}

impl UiLocale {
    /// Parse a locale tag, accepting the two the renderer writes.
    #[must_use]
    pub fn parse(tag: &str) -> Option<Self> {
        match tag.trim() {
            "zh-CN" => Some(Self::ZhCn),
            "en-US" => Some(Self::EnUs),
            _ => None,
        }
    }

    /// The tag the renderer uses.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    /// Whether the Chinese texts should be shown.
    #[must_use]
    pub const fn is_chinese(self) -> bool {
        matches!(self, Self::ZhCn)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiLocaleFile {
    language: String,
}

/// Reads and writes the locale mirror.
#[derive(Debug, Clone)]
pub struct UiLocaleStore {
    path: std::path::PathBuf,
}

impl UiLocaleStore {
    /// The store for `data_root`.
    #[must_use]
    pub fn in_data_dir(data_root: &Path) -> Self {
        Self {
            path: data_root.join(UI_LOCALE_FILE_NAME),
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The mirrored language, or `None` when nothing usable has been written.
    ///
    /// Every failure mode -- absent file, unreadable file, malformed JSON, an
    /// unrecognised tag -- returns `None` rather than guessing. The caller
    /// decides what to do with "no answer".
    #[must_use]
    pub fn load(&self) -> Option<UiLocale> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let parsed: UiLocaleFile = serde_json::from_str(&text).ok()?;
        UiLocale::parse(&parsed.language)
    }

    /// Record the renderer's choice.
    ///
    /// # Errors
    ///
    /// Returns a message when the directory or the file cannot be written. The
    /// caller treats a failure as "the mirror is stale", never as an error worth
    /// interrupting the user for.
    pub fn save(&self, locale: UiLocale) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create locale directory: {}", error.kind()))?;
        }
        let payload = serde_json::to_string(&UiLocaleFile {
            language: locale.tag().to_owned(),
        })
        .map_err(|error| format!("encode locale: {error}"))?;
        std::fs::write(&self.path, payload)
            .map_err(|error| format!("write locale file: {}", error.kind()))
    }
}
