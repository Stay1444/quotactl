pub mod anthropic;
pub mod openai;

use anyhow::Result;
use futures::future::join_all;

use crate::auth;
use crate::cache::{QuotaCache, QuotaSnapshot};
use crate::config::{Account, Config, Credentials, Provider};

pub trait UsageProvider {
    fn display_name(&self) -> &'static str;
    fn glyph(&self) -> &'static str;
    fn default_label_prefix(&self) -> &'static str;
    fn account_id_prefix(&self) -> &'static str;
    async fn login(&self) -> Result<Credentials>;
    async fn refresh_credentials(&self, credentials: &Credentials) -> Result<Credentials>;
    async fn fetch_quota(&self, account: &Account) -> QuotaSnapshot;
}

impl UsageProvider for Provider {
    fn display_name(&self) -> &'static str {
        match self {
            Provider::Anthropic => "Anthropic",
            Provider::OpenAI => "OpenAI",
        }
    }

    fn glyph(&self) -> &'static str {
        match self {
            Provider::Anthropic => "◈",
            Provider::OpenAI => "◆",
        }
    }

    fn default_label_prefix(&self) -> &'static str {
        match self {
            Provider::Anthropic => "claude",
            Provider::OpenAI => "chatgpt",
        }
    }

    fn account_id_prefix(&self) -> &'static str {
        match self {
            Provider::Anthropic => "ant",
            Provider::OpenAI => "oai",
        }
    }

    async fn login(&self) -> Result<Credentials> {
        match self {
            Provider::Anthropic => auth::anthropic::login().await,
            Provider::OpenAI => auth::openai::login().await,
        }
    }

    async fn refresh_credentials(&self, credentials: &Credentials) -> Result<Credentials> {
        match self {
            Provider::Anthropic => auth::anthropic::refresh(credentials).await,
            Provider::OpenAI => auth::openai::refresh(credentials).await,
        }
    }

    async fn fetch_quota(&self, account: &Account) -> QuotaSnapshot {
        match self {
            Provider::Anthropic => anthropic::fetch(account).await,
            Provider::OpenAI => openai::fetch(account).await,
        }
    }
}

pub async fn refresh_all(config: &mut Config) -> Result<QuotaCache> {
    // Refresh expired tokens first (sequentially, updates config in place)
    for account in config.accounts.iter_mut() {
        if account.credentials.is_expired() || should_backfill_account_identity(account) {
            match refresh_token(account).await {
                Ok(new_creds) => account.credentials = new_creds,
                Err(e) => eprintln!(
                    "  warn: token refresh failed for '{}': {}",
                    account.label, e
                ),
            }
        }
    }
    config.save().ok();

    let futures: Vec<_> = config.accounts.iter().map(fetch_one).collect();

    let snapshots: Vec<QuotaSnapshot> = join_all(futures).await;

    let mut cache = QuotaCache::load().unwrap_or_default();
    for snap in snapshots {
        cache.upsert(snap);
    }
    cache.save()?;
    Ok(cache)
}

fn should_backfill_account_identity(account: &Account) -> bool {
    matches!(account.provider, Provider::Anthropic)
        && (account.credentials.email.is_none() || account.credentials.account_id.is_none())
}

async fn refresh_token(account: &Account) -> Result<crate::config::Credentials> {
    account
        .provider
        .refresh_credentials(&account.credentials)
        .await
}

async fn fetch_one(account: &Account) -> QuotaSnapshot {
    account.provider.fetch_quota(account).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(provider: Provider, email: Option<&str>, account_id: Option<&str>) -> Account {
        Account {
            id: "id".to_string(),
            provider,
            label: "label".to_string(),
            credentials: Credentials {
                access_token: "token".to_string(),
                refresh_token: None,
                expires_at: None,
                email: email.map(str::to_string),
                account_id: account_id.map(str::to_string),
            },
        }
    }

    #[test]
    fn only_anthropic_accounts_with_missing_identity_are_backfilled() {
        assert!(should_backfill_account_identity(&account(
            Provider::Anthropic,
            None,
            Some("acct")
        )));
        assert!(should_backfill_account_identity(&account(
            Provider::Anthropic,
            Some("person@example.com"),
            None
        )));
        assert!(!should_backfill_account_identity(&account(
            Provider::Anthropic,
            Some("person@example.com"),
            Some("acct")
        )));
        assert!(!should_backfill_account_identity(&account(
            Provider::OpenAI,
            None,
            None
        )));
    }

    #[test]
    fn provider_metadata_is_stable_for_display_and_ids() {
        assert_eq!(Provider::Anthropic.display_name(), "Anthropic");
        assert_eq!(Provider::Anthropic.glyph(), "◈");
        assert_eq!(Provider::Anthropic.default_label_prefix(), "claude");
        assert_eq!(Provider::Anthropic.account_id_prefix(), "ant");

        assert_eq!(Provider::OpenAI.display_name(), "OpenAI");
        assert_eq!(Provider::OpenAI.glyph(), "◆");
        assert_eq!(Provider::OpenAI.default_label_prefix(), "chatgpt");
        assert_eq!(Provider::OpenAI.account_id_prefix(), "oai");
    }
}
