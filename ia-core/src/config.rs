use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::ai::types::{AiConfig, Provider};
use crate::error::{IaError, Result};

/// Sparse AI config overlay for layered resolution.
///
/// All fields are optional. Used by the `[ai-qa]` config section and
/// QA-specific environment variable overrides. During resolution, values
/// cascade: CLI flag → `[ai-qa]` → `[ai]` → error.
#[derive(Debug, Clone, Default)]
pub struct AiConfigOverlay {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub provider: Option<Provider>,
}

#[derive(Debug, Clone, Default)]
pub struct IaConfig {
    pub s3_access: Option<String>,
    pub s3_secret: Option<String>,
    pub cookies: HashMap<String, String>,
    pub general: GeneralConfig,
    pub logging: LoggingConfig,
    pub ai: Option<AiConfig>,
    pub ai_qa: Option<AiConfigOverlay>,
}

#[derive(Debug, Clone)]
pub struct GeneralConfig {
    pub host: String,
    /// Override the FTS API host (default: `be-api.us.archive.org`).
    pub fts_host: Option<String>,
    pub secure: bool,
    pub user_agent_suffix: Option<String>,
    pub screenname: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LoggingConfig {
    pub level: Option<String>,
    pub file: Option<PathBuf>,
    pub log_to_stdout: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            host: "archive.org".to_string(),
            fts_host: None,
            secure: true,
            user_agent_suffix: None,
            screenname: None,
        }
    }
}

impl IaConfig {
    /// Load config from the default config file location.
    /// Returns default config if no config file is found.
    pub fn load() -> Result<Self> {
        if let Some(path) = Self::find_config_file() {
            Self::load_from_file(&path)
        } else {
            let mut config = Self::default();
            config.apply_env_overrides();
            Ok(config)
        }
    }

    /// Load config from a specific file path.
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let mut ini = configparser::ini::Ini::new();
        ini.load(path).map_err(|e| IaError::Config(e.to_string()))?;

        let mut config = Self {
            s3_access: ini.get("s3", "access"),
            s3_secret: ini.get("s3", "secret"),
            ..Self::default()
        };

        // [cookies] section
        if let Some(cookies) = ini.get_map_ref().get("cookies") {
            for (key, val) in cookies {
                if let Some(v) = val {
                    config.cookies.insert(key.clone(), v.clone());
                }
            }
        }

        // [general] section
        if let Some(host) = ini.get("general", "host") {
            config.general.host = host;
        }
        config.general.fts_host = ini.get("general", "fts_host");
        if let Some(secure) = ini.get("general", "secure") {
            config.general.secure = parse_bool("general", "secure", &secure)?;
        }
        config.general.user_agent_suffix = ini.get("general", "user_agent_suffix");
        config.general.screenname = ini.get("general", "screenname");

        // [logging] section
        config.logging.level = ini.get("logging", "level");
        if let Some(file) = ini.get("logging", "file") {
            config.logging.file = Some(PathBuf::from(file));
        }
        if let Some(stdout) = ini.get("logging", "log_to_stdout") {
            config.logging.log_to_stdout = parse_bool("logging", "log_to_stdout", &stdout)?;
        }

        // [ai] section
        if ini.get_map_ref().contains_key("ai") {
            let mut ai = AiConfig::default();
            if let Some(url) = ini.get("ai", "base_url") {
                ai.base_url = url;
            }
            ai.api_key = ini.get("ai", "api_key");
            if let Some(model) = ini.get("ai", "model") {
                ai.model = model;
            }
            if let Some(temp) = ini.get("ai", "temperature") {
                if let Ok(t) = temp.parse::<f64>() {
                    ai.temperature = t;
                }
            }
            if let Some(tokens) = ini.get("ai", "max_tokens") {
                if let Ok(t) = tokens.parse::<u64>() {
                    ai.max_tokens = t;
                }
            }
            config.ai = Some(ai);
        }

        // [ai-qa] section (sparse overlay for QA-specific LLM config)
        if ini.get_map_ref().contains_key("ai-qa") {
            let qa = AiConfigOverlay {
                base_url: ini.get("ai-qa", "base_url"),
                api_key: ini.get("ai-qa", "api_key"),
                model: ini.get("ai-qa", "model"),
                temperature: ini
                    .get("ai-qa", "temperature")
                    .and_then(|s| s.parse::<f64>().ok()),
                max_tokens: ini
                    .get("ai-qa", "max_tokens")
                    .and_then(|s| s.parse::<u64>().ok()),
                provider: ini
                    .get("ai-qa", "provider")
                    .and_then(|s| s.parse::<Provider>().ok()),
            };
            config.ai_qa = Some(qa);
        }

        config.apply_env_overrides();
        Ok(config)
    }

    /// Apply environment variable overrides.
    fn apply_env_overrides(&mut self) {
        if let Ok(access) = std::env::var("IA_ACCESS_KEY_ID") {
            if let Ok(secret) = std::env::var("IA_SECRET_ACCESS_KEY") {
                self.s3_access = Some(access);
                self.s3_secret = Some(secret);
            }
        }

        // AI env var overrides
        let has_ai_env = std::env::var("IA_AI_BASE_URL").is_ok()
            || std::env::var("IA_AI_API_KEY").is_ok()
            || std::env::var("IA_AI_MODEL").is_ok();

        if has_ai_env {
            let ai = self.ai.get_or_insert_with(AiConfig::default);
            if let Ok(url) = std::env::var("IA_AI_BASE_URL") {
                ai.base_url = url;
            }
            if let Ok(key) = std::env::var("IA_AI_API_KEY") {
                ai.api_key = Some(key);
            }
            if let Ok(model) = std::env::var("IA_AI_MODEL") {
                ai.model = model;
            }
        }

        // AI QA env var overrides (IA_AI_QA_*)
        let has_ai_qa_env = std::env::var("IA_AI_QA_BASE_URL").is_ok()
            || std::env::var("IA_AI_QA_API_KEY").is_ok()
            || std::env::var("IA_AI_QA_MODEL").is_ok()
            || std::env::var("IA_AI_QA_PROVIDER").is_ok();

        if has_ai_qa_env {
            let qa = self.ai_qa.get_or_insert_with(AiConfigOverlay::default);
            if let Ok(url) = std::env::var("IA_AI_QA_BASE_URL") {
                qa.base_url = Some(url);
            }
            if let Ok(key) = std::env::var("IA_AI_QA_API_KEY") {
                qa.api_key = Some(key);
            }
            if let Ok(model) = std::env::var("IA_AI_QA_MODEL") {
                qa.model = Some(model);
            }
            if let Ok(p) = std::env::var("IA_AI_QA_PROVIDER") {
                qa.provider = p.parse::<Provider>().ok();
            }
        }
    }

    /// Find the config file, checking locations in priority order.
    pub fn find_config_file() -> Option<PathBuf> {
        // 1. IA_CONFIG_FILE env var
        if let Ok(path) = std::env::var("IA_CONFIG_FILE") {
            let p = PathBuf::from(path);
            if p.exists() {
                return Some(p);
            }
        }

        // 2. $XDG_CONFIG_HOME/internetarchive/ia.ini
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let p = PathBuf::from(xdg).join("internetarchive").join("ia.ini");
            if p.exists() {
                return Some(p);
            }
        }

        // 3. ~/.config/internetarchive/ia.ini (default XDG)
        if let Some(home) = dirs_path() {
            let p = home.join(".config").join("internetarchive").join("ia.ini");
            if p.exists() {
                return Some(p);
            }

            // 4. ~/.config/ia.ini (legacy)
            let p = home.join(".config").join("ia.ini");
            if p.exists() {
                return Some(p);
            }

            // 5. ~/.ia (legacy)
            let p = home.join(".ia");
            if p.exists() {
                return Some(p);
            }
        }

        None
    }

    /// The protocol to use for requests.
    pub fn protocol(&self) -> &str {
        if self.general.secure {
            "https"
        } else {
            "http"
        }
    }

    /// Serialize config to JSON, optionally redacting secrets.
    ///
    /// Identifiers (S3 access key, logged-in-user cookie) are always shown.
    /// Secrets (S3 secret key, logged-in-sig cookie, AI API key) are redacted
    /// unless `show_secrets` is true.
    pub fn to_json(&self, show_secrets: bool) -> serde_json::Value {
        let redacted = serde_json::json!("REDACTED");

        let s3_access = self
            .s3_access
            .as_deref()
            .map(|s| serde_json::Value::String(s.to_owned()))
            .unwrap_or(serde_json::Value::Null);
        let s3_secret = if show_secrets {
            self.s3_secret
                .as_deref()
                .map(|s| serde_json::Value::String(s.to_owned()))
                .unwrap_or(serde_json::Value::Null)
        } else {
            redacted.clone()
        };

        let s3 = serde_json::json!({
            "access": s3_access,
            "secret": s3_secret,
        });

        let cookies: serde_json::Value = {
            let mut map = serde_json::Map::new();
            for (key, value) in &self.cookies {
                let is_secret = key == "logged-in-sig";
                if is_secret && !show_secrets {
                    map.insert(key.clone(), redacted.clone());
                } else {
                    map.insert(key.clone(), serde_json::Value::String(value.clone()));
                }
            }
            serde_json::Value::Object(map)
        };

        let general = serde_json::json!({
            "host": self.general.host,
            "secure": self.general.secure,
            "screenname": self.general.screenname,
            "user_agent_suffix": self.general.user_agent_suffix,
        });

        let logging = serde_json::json!({
            "level": self.logging.level,
            "file": self.logging.file.as_ref().map(|p| p.display().to_string()),
            "log_to_stdout": self.logging.log_to_stdout,
        });

        let mut obj = serde_json::json!({
            "s3": s3,
            "cookies": cookies,
            "general": general,
            "logging": logging,
        });

        if let Some(ai) = &self.ai {
            let ai_val = serde_json::json!({
                "base_url": ai.base_url,
                "api_key": if show_secrets {
                    serde_json::json!(ai.api_key)
                } else {
                    redacted.clone()
                },
                "model": ai.model,
                "temperature": ai.temperature,
                "max_tokens": ai.max_tokens,
            });
            obj["ai"] = ai_val;
        }

        if let Some(qa) = &self.ai_qa {
            let mut qa_obj = serde_json::Map::new();
            if let Some(url) = &qa.base_url {
                qa_obj.insert("base_url".into(), serde_json::json!(url));
            }
            if qa.api_key.is_some() {
                qa_obj.insert(
                    "api_key".into(),
                    if show_secrets {
                        serde_json::json!(qa.api_key)
                    } else {
                        redacted.clone()
                    },
                );
            }
            if let Some(model) = &qa.model {
                qa_obj.insert("model".into(), serde_json::json!(model));
            }
            if let Some(temp) = qa.temperature {
                qa_obj.insert("temperature".into(), serde_json::json!(temp));
            }
            if let Some(tokens) = qa.max_tokens {
                qa_obj.insert("max_tokens".into(), serde_json::json!(tokens));
            }
            if let Some(provider) = &qa.provider {
                qa_obj.insert("provider".into(), serde_json::json!(provider));
            }
            obj["ai-qa"] = serde_json::Value::Object(qa_obj);
        }

        obj
    }

    /// Write authentication credentials to a config file, merging with existing content.
    ///
    /// Creates parent directories (mode 0o700) and sets file permissions to 0o600.
    pub fn write_config_file(auth: &crate::auth::AuthConfig, path: &Path) -> Result<()> {
        // Create parent directories if needed
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
            }
        }

        // Load existing config or start fresh
        let mut ini = configparser::ini::Ini::new();
        if path.exists() {
            let _ = ini.load(path); // ignore errors on existing file — we'll overwrite
        }

        // Merge auth values
        ini.set("s3", "access", Some(auth.s3_access.clone()));
        ini.set("s3", "secret", Some(auth.s3_secret.clone()));
        ini.set(
            "cookies",
            "logged-in-user",
            Some(auth.logged_in_user.clone()),
        );
        ini.set("cookies", "logged-in-sig", Some(auth.logged_in_sig.clone()));
        ini.set("general", "screenname", Some(auth.screenname.clone()));

        // Write the INI file
        ini.write(path)
            .map_err(|e| IaError::Config(format!("failed to write config: {e}")))?;

        // Set file permissions to 0o600 (owner read/write only)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }

        Ok(())
    }

    /// Find the config file to write to, falling back to the XDG default.
    ///
    /// Priority: existing file (same search as `find_config_file`) then XDG default path.
    pub fn find_or_default_config_path() -> PathBuf {
        if let Some(existing) = Self::find_config_file() {
            return existing;
        }

        // Default to XDG location
        let config_home = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty() && PathBuf::from(s).is_absolute())
            .map(PathBuf::from)
            .or_else(|| dirs_path().map(|h| h.join(".config")))
            .unwrap_or_else(|| PathBuf::from(".config"));

        config_home.join("internetarchive").join("ia.ini")
    }
}

/// Read a boolean config value: `true`, `yes`, `on`, `1` are true and
/// `false`, `no`, `off`, `0` are false, trimmed and in any case.
///
/// Anything else is an error naming the key and the value, so a value
/// that cannot be read never silently means false (for `secure`, plain
/// HTTP).
fn parse_bool(section: &str, key: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(IaError::Config(format!(
            "[{section}] {key} = {value:?} is not a boolean \
             (use true/false, yes/no, on/off or 1/0)"
        ))),
    }
}

fn dirs_path() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn default_config_has_sane_values() {
        let config = IaConfig::default();
        assert_eq!(config.general.host, "archive.org");
        assert!(config.general.secure);
        assert!(config.s3_access.is_none());
        assert!(config.s3_secret.is_none());
        assert_eq!(config.protocol(), "https");
    }

    #[test]
    fn load_from_ini_file() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[s3]").unwrap();
        writeln!(f, "access = test_access").unwrap();
        writeln!(f, "secret = test_secret").unwrap();
        writeln!(f, "[general]").unwrap();
        writeln!(f, "host = test.archive.org").unwrap();
        writeln!(f, "secure = false").unwrap();
        writeln!(f, "user_agent_suffix = MyApp/1.0").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        assert_eq!(config.s3_access.as_deref(), Some("test_access"));
        assert_eq!(config.s3_secret.as_deref(), Some("test_secret"));
        assert_eq!(config.general.host, "test.archive.org");
        assert!(!config.general.secure);
        assert_eq!(
            config.general.user_agent_suffix.as_deref(),
            Some("MyApp/1.0")
        );
        assert_eq!(config.protocol(), "http");
    }

    fn load_ini(text: &str) -> Result<IaConfig> {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        std::fs::write(&ini_path, text).unwrap();
        IaConfig::load_from_file(&ini_path)
    }

    #[test]
    fn secure_accepts_every_boolean_spelling() {
        for value in ["true", "TRUE", " Yes ", "yes", "on", "On", "1"] {
            let config = load_ini(&format!("[general]\nsecure = {value}\n")).unwrap();
            assert!(config.general.secure, "secure = {value:?}");
            assert_eq!(config.protocol(), "https", "secure = {value:?}");
        }
        for value in ["false", "FALSE", " No ", "no", "off", "Off", "0"] {
            let config = load_ini(&format!("[general]\nsecure = {value}\n")).unwrap();
            assert!(!config.general.secure, "secure = {value:?}");
            assert_eq!(config.protocol(), "http", "secure = {value:?}");
        }
    }

    #[test]
    fn secure_with_an_unrecognised_value_is_an_error() {
        for value in ["ture", "y", "2", "enabled"] {
            let err = load_ini(&format!("[general]\nsecure = {value}\n")).unwrap_err();
            let IaError::Config(msg) = &err else {
                panic!("secure = {value:?}: expected IaError::Config, got {err:?}");
            };
            assert!(msg.contains("secure"), "message names the key: {msg}");
            assert!(msg.contains(value), "message names the value: {msg}");
        }
    }

    #[test]
    fn log_to_stdout_accepts_every_boolean_spelling() {
        for value in ["true", "yes", "ON", "1"] {
            let config = load_ini(&format!("[logging]\nlog_to_stdout = {value}\n")).unwrap();
            assert!(config.logging.log_to_stdout, "log_to_stdout = {value:?}");
        }
        for value in ["false", "no", "OFF", "0"] {
            let config = load_ini(&format!("[logging]\nlog_to_stdout = {value}\n")).unwrap();
            assert!(!config.logging.log_to_stdout, "log_to_stdout = {value:?}");
        }
        let err = load_ini("[logging]\nlog_to_stdout = maybe\n").unwrap_err();
        let IaError::Config(msg) = &err else {
            panic!("expected IaError::Config, got {err:?}");
        };
        assert!(
            msg.contains("log_to_stdout") && msg.contains("maybe"),
            "{msg}"
        );
    }

    #[test]
    fn default_config_when_no_file() {
        let config = IaConfig::default();
        assert_eq!(config.general.host, "archive.org");
        assert!(config.general.secure);
    }

    #[test]
    fn insecure_protocol() {
        let mut config = IaConfig::default();
        config.general.secure = false;
        assert_eq!(config.protocol(), "http");
    }

    #[test]
    fn default_config_has_no_ai() {
        let config = IaConfig::default();
        assert!(config.ai.is_none());
    }

    #[test]
    fn load_ai_section_from_ini() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai]").unwrap();
        writeln!(f, "base_url = http://localhost:11434/v1").unwrap();
        writeln!(f, "api_key = sk-test-key").unwrap();
        writeln!(f, "model = llama3").unwrap();
        writeln!(f, "temperature = 0.5").unwrap();
        writeln!(f, "max_tokens = 2048").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        let ai = config.ai.unwrap();
        assert_eq!(ai.base_url, "http://localhost:11434/v1");
        assert_eq!(ai.api_key.as_deref(), Some("sk-test-key"));
        assert_eq!(ai.model, "llama3");
        assert_eq!(ai.temperature, 0.5);
        assert_eq!(ai.max_tokens, 2048);
    }

    #[test]
    fn ai_section_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai]").unwrap();
        writeln!(f, "api_key = sk-test").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        let ai = config.ai.unwrap();
        assert_eq!(ai.base_url, "https://api.openai.com/v1");
        assert_eq!(ai.model, "gpt-4o-mini");
        assert_eq!(ai.temperature, 0.2);
        assert_eq!(ai.max_tokens, 4096);
    }

    #[test]
    fn missing_ai_section_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[general]").unwrap();
        writeln!(f, "host = archive.org").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        assert!(config.ai.is_none());
    }

    #[test]
    fn ai_env_var_overrides() {
        // Use unique env var names to avoid test interference, but we must test
        // the real env var names. Use a serial approach: set, test, clean up.
        // Note: these tests can interfere with parallel tests that call
        // apply_env_overrides(), but the env vars are cleaned up immediately.
        std::env::set_var("IA_AI_BASE_URL", "http://test:8080/v1");
        std::env::set_var("IA_AI_API_KEY", "env-key");
        std::env::set_var("IA_AI_MODEL", "env-model");

        let mut config = IaConfig::default();
        config.apply_env_overrides();

        // Clean up before assertions to minimize window
        std::env::remove_var("IA_AI_BASE_URL");
        std::env::remove_var("IA_AI_API_KEY");
        std::env::remove_var("IA_AI_MODEL");

        let ai = config.ai.unwrap();
        assert_eq!(ai.base_url, "http://test:8080/v1");
        assert_eq!(ai.api_key.as_deref(), Some("env-key"));
        assert_eq!(ai.model, "env-model");
    }

    #[test]
    fn write_config_creates_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");

        let auth = crate::auth::AuthConfig {
            s3_access: "new-access".into(),
            s3_secret: "new-secret".into(),
            logged_in_user: "user%40example.com".into(),
            logged_in_sig: "sig-value".into(),
            screenname: "testuser".into(),
            itemname: Some("@testuser".into()),
        };

        let result = IaConfig::write_config_file(&auth, &ini_path);
        assert!(
            result.is_ok(),
            "write_config_file failed: {:?}",
            result.err()
        );

        // Read it back and verify
        let config = IaConfig::load_from_file(&ini_path).unwrap();
        assert_eq!(config.s3_access.as_deref(), Some("new-access"));
        assert_eq!(config.s3_secret.as_deref(), Some("new-secret"));
        assert_eq!(
            config.cookies.get("logged-in-user").map(|s| s.as_str()),
            Some("user%40example.com")
        );
        assert_eq!(
            config.cookies.get("logged-in-sig").map(|s| s.as_str()),
            Some("sig-value")
        );
        assert_eq!(config.general.screenname.as_deref(), Some("testuser"));
    }

    #[test]
    fn write_config_merges_with_existing() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");

        // Create an existing config with custom settings
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[general]").unwrap();
        writeln!(f, "host = custom.archive.org").unwrap();
        writeln!(f, "user_agent_suffix = MyApp/1.0").unwrap();
        writeln!(f, "[logging]").unwrap();
        writeln!(f, "level = debug").unwrap();
        drop(f);

        let auth = crate::auth::AuthConfig {
            s3_access: "merged-access".into(),
            s3_secret: "merged-secret".into(),
            logged_in_user: "user%40example.com".into(),
            logged_in_sig: "sig-value".into(),
            screenname: "testuser".into(),
            itemname: None,
        };

        IaConfig::write_config_file(&auth, &ini_path).unwrap();

        // Verify auth values were written
        let config = IaConfig::load_from_file(&ini_path).unwrap();
        assert_eq!(config.s3_access.as_deref(), Some("merged-access"));
        assert_eq!(config.s3_secret.as_deref(), Some("merged-secret"));

        // Verify existing settings were preserved
        assert_eq!(config.general.host, "custom.archive.org");
        assert_eq!(
            config.general.user_agent_suffix.as_deref(),
            Some("MyApp/1.0")
        );
        assert_eq!(config.logging.level.as_deref(), Some("debug"));
    }

    #[test]
    fn write_config_creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("subdir").join("nested").join("ia.ini");

        let auth = crate::auth::AuthConfig {
            s3_access: "access".into(),
            s3_secret: "secret".into(),
            logged_in_user: "user".into(),
            logged_in_sig: "sig".into(),
            screenname: "test".into(),
            itemname: None,
        };

        let result = IaConfig::write_config_file(&auth, &ini_path);
        assert!(result.is_ok());
        assert!(ini_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_config_sets_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");

        let auth = crate::auth::AuthConfig {
            s3_access: "access".into(),
            s3_secret: "secret".into(),
            logged_in_user: "user".into(),
            logged_in_sig: "sig".into(),
            screenname: "test".into(),
            itemname: None,
        };

        IaConfig::write_config_file(&auth, &ini_path).unwrap();

        let perms = std::fs::metadata(&ini_path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600);
    }

    #[test]
    fn config_to_json_redacts_secrets_but_shows_identifiers() {
        let mut config = IaConfig::default();
        config.s3_access = Some("my-access-key".into());
        config.s3_secret = Some("my-secret-key".into());
        config
            .cookies
            .insert("logged-in-user".into(), "user%40example.com".into());
        config
            .cookies
            .insert("logged-in-sig".into(), "secret-sig".into());
        config.general.screenname = Some("testuser".into());

        let json = config.to_json(false); // show_secrets=false (default)
        let obj = json.as_object().unwrap();

        // S3 access (identifier) should be shown
        let s3 = obj["s3"].as_object().unwrap();
        assert_eq!(s3["access"], "my-access-key");
        // S3 secret should be redacted
        assert_eq!(s3["secret"], "REDACTED");

        // logged-in-user (identifier) should be shown
        let cookies = obj["cookies"].as_object().unwrap();
        assert_eq!(cookies["logged-in-user"], "user%40example.com");
        // logged-in-sig (secret) should be redacted
        assert_eq!(cookies["logged-in-sig"], "REDACTED");

        // General should NOT be redacted
        let general = obj["general"].as_object().unwrap();
        assert_eq!(general["screenname"], "testuser");
    }

    #[test]
    fn default_config_has_no_ai_qa() {
        let config = IaConfig::default();
        assert!(config.ai_qa.is_none());
    }

    #[test]
    fn load_ai_qa_section_from_ini() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai-qa]").unwrap();
        writeln!(f, "base_url = https://api.anthropic.com").unwrap();
        writeln!(f, "api_key = sk-ant-test").unwrap();
        writeln!(f, "model = claude-sonnet-4-6").unwrap();
        writeln!(f, "temperature = 0.1").unwrap();
        writeln!(f, "max_tokens = 8192").unwrap();
        writeln!(f, "provider = anthropic").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        let qa = config.ai_qa.unwrap();
        assert_eq!(qa.base_url.as_deref(), Some("https://api.anthropic.com"));
        assert_eq!(qa.api_key.as_deref(), Some("sk-ant-test"));
        assert_eq!(qa.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(qa.temperature, Some(0.1));
        assert_eq!(qa.max_tokens, Some(8192));
        assert_eq!(qa.provider, Some(Provider::Anthropic));
    }

    #[test]
    fn ai_qa_section_sparse() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai-qa]").unwrap();
        writeln!(f, "model = claude-sonnet-4-6").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        let qa = config.ai_qa.unwrap();
        assert!(qa.base_url.is_none());
        assert!(qa.api_key.is_none());
        assert_eq!(qa.model.as_deref(), Some("claude-sonnet-4-6"));
        assert!(qa.temperature.is_none());
        assert!(qa.max_tokens.is_none());
        assert!(qa.provider.is_none());
    }

    #[test]
    fn missing_ai_qa_section_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai]").unwrap();
        writeln!(f, "model = gpt-4o").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        assert!(config.ai_qa.is_none());
    }

    #[test]
    fn ai_qa_and_ai_sections_independent() {
        let dir = tempfile::tempdir().unwrap();
        let ini_path = dir.path().join("ia.ini");
        let mut f = std::fs::File::create(&ini_path).unwrap();
        writeln!(f, "[ai]").unwrap();
        writeln!(f, "model = gpt-4o").unwrap();
        writeln!(f, "base_url = https://api.openai.com/v1").unwrap();
        writeln!(f, "[ai-qa]").unwrap();
        writeln!(f, "model = claude-sonnet-4-6").unwrap();
        writeln!(f, "provider = anthropic").unwrap();

        let config = IaConfig::load_from_file(&ini_path).unwrap();
        let ai = config.ai.unwrap();
        assert_eq!(ai.model, "gpt-4o");

        let qa = config.ai_qa.unwrap();
        assert_eq!(qa.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(qa.provider, Some(Provider::Anthropic));
        // QA doesn't inherit from [ai] — that's done in the CLI layer
        assert!(qa.base_url.is_none());
    }

    #[test]
    fn ai_qa_env_var_overrides() {
        std::env::set_var("IA_AI_QA_BASE_URL", "https://api.anthropic.com");
        std::env::set_var("IA_AI_QA_API_KEY", "qa-env-key");
        std::env::set_var("IA_AI_QA_MODEL", "qa-env-model");
        std::env::set_var("IA_AI_QA_PROVIDER", "anthropic");

        let mut config = IaConfig::default();
        config.apply_env_overrides();

        std::env::remove_var("IA_AI_QA_BASE_URL");
        std::env::remove_var("IA_AI_QA_API_KEY");
        std::env::remove_var("IA_AI_QA_MODEL");
        std::env::remove_var("IA_AI_QA_PROVIDER");

        let qa = config.ai_qa.unwrap();
        assert_eq!(qa.base_url.as_deref(), Some("https://api.anthropic.com"));
        assert_eq!(qa.api_key.as_deref(), Some("qa-env-key"));
        assert_eq!(qa.model.as_deref(), Some("qa-env-model"));
        assert_eq!(qa.provider, Some(Provider::Anthropic));
    }

    #[test]
    fn to_json_includes_ai_qa() {
        let mut config = IaConfig::default();
        config.ai_qa = Some(AiConfigOverlay {
            model: Some("claude-sonnet-4-6".into()),
            base_url: Some("https://api.anthropic.com".into()),
            api_key: Some("secret-key".into()),
            provider: Some(Provider::Anthropic),
            ..AiConfigOverlay::default()
        });

        let json = config.to_json(false);
        let qa = json["ai-qa"].as_object().unwrap();
        assert_eq!(qa["model"], "claude-sonnet-4-6");
        assert_eq!(qa["base_url"], "https://api.anthropic.com");
        assert_eq!(qa["api_key"], "REDACTED");
        assert_eq!(qa["provider"], "anthropic");

        // With secrets shown
        let json = config.to_json(true);
        let qa = json["ai-qa"].as_object().unwrap();
        assert_eq!(qa["api_key"], "secret-key");
    }

    #[test]
    fn config_to_json_show_secrets() {
        let mut config = IaConfig::default();
        config.s3_access = Some("my-access-key".into());
        config.s3_secret = Some("my-secret-key".into());
        config
            .cookies
            .insert("logged-in-user".into(), "user%40example.com".into());
        config
            .cookies
            .insert("logged-in-sig".into(), "secret-sig".into());

        let json = config.to_json(true); // show_secrets=true
        let s3 = json["s3"].as_object().unwrap();
        assert_eq!(s3["access"], "my-access-key");
        assert_eq!(s3["secret"], "my-secret-key");

        let cookies = json["cookies"].as_object().unwrap();
        assert_eq!(cookies["logged-in-user"], "user%40example.com");
        assert_eq!(cookies["logged-in-sig"], "secret-sig");
    }
}
