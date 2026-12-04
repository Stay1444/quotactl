use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Anthropic,
    OpenAI,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub email: Option<String>,
    pub account_id: Option<String>,
}

impl Credentials {
    pub fn is_expired(&self) -> bool {
        self.expires_at
            .map(|e| Utc::now() >= e - chrono::Duration::minutes(5))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub provider: Provider,
    pub label: String,
    pub credentials: Credentials,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    pub accounts: Vec<Account>,
}

impl Config {
    pub fn config_path() -> PathBuf {
        project_dirs()
            .map(|d| d.config_dir().join("accounts.json"))
            .unwrap_or_else(|| PathBuf::from(".quotactl.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        let mut config: Config = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config at {}", path.display()))?;
            serde_json::from_str(&raw).context("parsing config")?
        } else {
            Config::default()
        };
        if let Some(cc) = claude_code_account() {
            if !config.accounts.iter().any(|a| {
                a.provider == Provider::Anthropic && a.credentials.email == cc.credentials.email
            }) {
                config.accounts.insert(0, cc);
            }
        }
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        ensure_private_parent(&path)?;
        let mut config = self.clone();
        config.accounts.retain(|a| a.id != CLAUDE_CODE_ID);
        let raw = serde_json::to_string_pretty(&config)?;
        write_private_file(&path, raw.as_bytes())?;
        Ok(())
    }

    pub fn add_account(&mut self, account: Account) {
        self.accounts.retain(|a| a.id != account.id);
        self.accounts.push(account);
    }

    pub fn remove_by_label_or_id(&mut self, query: &str) -> Option<Account> {
        if let Some(pos) = self
            .accounts
            .iter()
            .position(|a| a.id == query || a.label == query)
        {
            Some(self.accounts.remove(pos))
        } else {
            None
        }
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }
}

const CLAUDE_CODE_ID: &str = "ant-claude-code";

/// The account Claude Code is logged into (~/.claude/.credentials.json), never persisted.
fn claude_code_account() -> Option<Account> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    let read = |p: &str| -> Option<serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(home.join(p)).ok()?).ok()
    };
    let creds = read(".claude/.credentials.json")?;
    let oauth = creds.get("claudeAiOauth")?;
    let profile = read(".claude.json").unwrap_or_default();
    Some(Account {
        id: CLAUDE_CODE_ID.to_string(),
        provider: Provider::Anthropic,
        label: "claude-code".to_string(),
        credentials: Credentials {
            access_token: oauth["accessToken"].as_str()?.to_string(),
            // Don't refresh: rotating the refresh token would log Claude Code out.
            refresh_token: None,
            expires_at: oauth["expiresAt"].as_i64().and_then(DateTime::from_timestamp_millis),
            email: profile["oauthAccount"]["emailAddress"].as_str().map(str::to_string),
            account_id: oauth["accountUuid"].as_str().map(str::to_string),
        },
    })
}

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("", "", "quotactl")
}

pub fn cache_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.cache_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".quotactl-cache"))
}

pub fn ensure_private_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        set_private_dir_permissions(parent)?;
    }
    Ok(())
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    set_private_file_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_file_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn account(id: &str, label: &str) -> Account {
        Account {
            id: id.to_string(),
            provider: Provider::OpenAI,
            label: label.to_string(),
            credentials: Credentials {
                access_token: "token".to_string(),
                refresh_token: None,
                expires_at: None,
                email: None,
                account_id: None,
            },
        }
    }

    #[test]
    fn credentials_expire_with_five_minute_skew() {
        let expired = Credentials {
            access_token: "token".to_string(),
            refresh_token: None,
            expires_at: Some(Utc::now() + Duration::minutes(4)),
            email: None,
            account_id: None,
        };
        let fresh = Credentials {
            expires_at: Some(Utc::now() + Duration::minutes(10)),
            ..expired.clone()
        };
        let no_expiry = Credentials {
            expires_at: None,
            ..expired.clone()
        };

        assert!(expired.is_expired());
        assert!(!fresh.is_expired());
        assert!(!no_expiry.is_expired());
    }

    #[test]
    fn add_account_replaces_same_id() {
        let mut config = Config::default();

        config.add_account(account("same", "old"));
        config.add_account(account("same", "new"));

        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].label, "new");
    }

    #[test]
    fn remove_by_label_or_id_matches_either_field() {
        let mut config = Config::default();
        config.add_account(account("id-1", "first"));
        config.add_account(account("id-2", "second"));

        assert_eq!(config.remove_by_label_or_id("first").unwrap().id, "id-1");
        assert_eq!(
            config.remove_by_label_or_id("id-2").unwrap().label,
            "second"
        );
        assert!(config.remove_by_label_or_id("missing").is_none());
    }

    #[test]
    fn find_mut_returns_matching_account() {
        let mut config = Config::default();
        config.add_account(account("id-1", "first"));

        config.find_mut("id-1").unwrap().label = "updated".to_string();

        assert_eq!(config.accounts[0].label, "updated");
        assert!(config.find_mut("missing").is_none());
    }
}
