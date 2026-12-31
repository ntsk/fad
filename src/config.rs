use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;

#[derive(Deserialize)]
pub struct Config {
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub oauth: OauthConfig,
}

#[derive(Deserialize, Default)]
pub struct OauthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
}

impl Config {
    pub fn app_id(&self) -> Result<&str> {
        match self.app_id.as_deref() {
            Some(app_id) => Ok(app_id),
            None => bail!(
                "app_id is not set in {}\nRun `fad use` to select an app, or add:\n\n  app_id = \"1:1234567890:android:0a1b2c3d4e5f\"",
                config_path()?.display()
            ),
        }
    }

    pub fn project_number(&self) -> Result<String> {
        let app_id = self.app_id()?;
        let parts: Vec<&str> = app_id.split(':').collect();
        match parts.as_slice() {
            [_, number, _, _]
                if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) =>
            {
                Ok((*number).to_string())
            }
            _ => bail!(
                "invalid app_id \"{app_id}\": expected format like 1:1234567890:android:0a1b2c3d4e5f"
            ),
        }
    }
}

pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir).join("fad"));
    }
    let home = dirs::home_dir().context("could not determine home directory")?;
    Ok(home.join(".config").join("fad"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn load_optional() -> Result<Option<Config>> {
    let path = config_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context(format!("failed to read {}", path.display())),
    };
    let config =
        toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(Some(config))
}

pub fn load() -> Result<Config> {
    match load_optional()? {
        Some(config) => Ok(config),
        None => bail!(
            "config file not found: {}\nRun `fad login` to select an app, or create the file with:\n\n  app_id = \"1:1234567890:android:0a1b2c3d4e5f\"",
            config_path()?.display()
        ),
    }
}

pub fn save_app_id(app_id: &str) -> Result<()> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let path = config_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context(format!("failed to read {}", path.display())),
    };
    let updated =
        set_app_id(&text, app_id).with_context(|| format!("failed to parse {}", path.display()))?;
    std::fs::write(&path, updated).with_context(|| format!("failed to write {}", path.display()))
}

fn set_app_id(text: &str, app_id: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    match doc
        .get_mut("app_id")
        .and_then(toml_edit::Item::as_value_mut)
    {
        Some(value) => {
            let decor = value.decor().clone();
            *value = toml_edit::Value::from(app_id);
            *value.decor_mut() = decor;
        }
        None => doc["app_id"] = toml_edit::value(app_id),
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_project_number_from_app_id() {
        let config: Config =
            toml::from_str("app_id = \"1:1234567890:android:0a1b2c3d4e5f\"").unwrap();
        assert_eq!(config.project_number().unwrap(), "1234567890");
    }

    #[test]
    fn rejects_invalid_app_id() {
        let config: Config = toml::from_str("app_id = \"not-an-app-id\"").unwrap();
        assert!(config.project_number().is_err());
    }

    #[test]
    fn parses_optional_oauth_section() {
        let config: Config = toml::from_str(
            "app_id = \"1:1:android:a\"\n[oauth]\nclient_id = \"cid\"\nclient_secret = \"cs\"",
        )
        .unwrap();
        assert_eq!(config.oauth.client_id.as_deref(), Some("cid"));
        assert_eq!(config.oauth.client_secret.as_deref(), Some("cs"));
    }

    #[test]
    fn parses_config_with_only_oauth_section() {
        let config: Config =
            toml::from_str("[oauth]\nclient_id = \"cid\"\nclient_secret = \"cs\"").unwrap();
        assert!(config.app_id.is_none());
        assert_eq!(config.oauth.client_id.as_deref(), Some("cid"));
    }

    #[test]
    fn missing_app_id_points_to_fad_use() {
        let config: Config = toml::from_str("[oauth]\nclient_id = \"cid\"").unwrap();
        let message = config.app_id().unwrap_err().to_string();
        assert!(message.contains("app_id is not set"));
        assert!(message.contains("fad use"));
        assert!(config.project_number().is_err());
    }

    #[test]
    fn set_app_id_creates_entry_in_empty_config() {
        assert_eq!(
            set_app_id("", "1:1:android:a").unwrap(),
            "app_id = \"1:1:android:a\"\n"
        );
    }

    #[test]
    fn set_app_id_preserves_comments_and_unknown_keys() {
        let text = "# my target\napp_id = \"1:1:android:old\" # staging\nfuture_key = true\n\n# custom client\n[oauth]\nclient_id = \"cid\"\n";

        let updated = set_app_id(text, "1:2:android:new").unwrap();

        assert_eq!(
            updated,
            "# my target\napp_id = \"1:2:android:new\" # staging\nfuture_key = true\n\n# custom client\n[oauth]\nclient_id = \"cid\"\n"
        );
    }

    #[test]
    fn set_app_id_adds_entry_before_oauth_section() {
        let text = "# custom client\n[oauth]\nclient_id = \"cid\"\n";

        let updated = set_app_id(text, "1:1:android:a").unwrap();

        assert!(updated.contains("# custom client\n[oauth]\nclient_id = \"cid\"\n"));
        let config: Config = toml::from_str(&updated).unwrap();
        assert_eq!(config.app_id().unwrap(), "1:1:android:a");
        assert_eq!(config.oauth.client_id.as_deref(), Some("cid"));
    }

    #[test]
    fn set_app_id_rejects_invalid_toml() {
        assert!(set_app_id("app_id = ", "1:1:android:a").is_err());
    }
}
