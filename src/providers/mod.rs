pub mod anthropic;
pub mod openai;

use anyhow::Result;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use futures::future::join_all;
use serde_json::Value;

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

fn json_datetime_at(json: &Value, paths: &[&str]) -> Option<DateTime<Utc>> {
    paths
        .iter()
        .filter_map(|path| json.pointer(path))
        .find_map(datetime_from_value)
}

fn datetime_from_value(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::String(raw) => datetime_from_str(raw),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .and_then(datetime_from_timestamp),
        _ => None,
    }
}

fn datetime_from_str(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            trimmed
                .parse::<i64>()
                .ok()
                .and_then(datetime_from_timestamp)
        })
}

fn datetime_from_timestamp(timestamp: i64) -> Option<DateTime<Utc>> {
    let secs = if timestamp > 10_000_000_000 {
        timestamp / 1000
    } else {
        timestamp
    };
    DateTime::from_timestamp(secs, 0)
}

fn next_monthly_anniversary_after(
    started_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut year = now.year();
    let mut month = now.month();

    for _ in 0..14 {
        let candidate = monthly_anniversary(started_at, year, month)?;
        if candidate > now {
            return Some(candidate);
        }

        if month == 12 {
            year += 1;
            month = 1;
        } else {
            month += 1;
        }
    }

    None
}

fn monthly_anniversary(started_at: DateTime<Utc>, year: i32, month: u32) -> Option<DateTime<Utc>> {
    let day = started_at.day().min(days_in_month(year, month)?);
    Utc.with_ymd_and_hms(
        year,
        month,
        day,
        started_at.hour(),
        started_at.minute(),
        started_at.second(),
    )
    .single()
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };

    Utc.with_ymd_and_hms(next_year, next_month, 1, 0, 0, 0)
        .single()
        .map(|first_of_next| (first_of_next - chrono::Duration::days(1)).day())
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

    #[test]
    fn json_datetime_at_reads_rfc3339_and_unix_millis() {
        let json = serde_json::json!({
            "subscription": {
                "expires_at": "2026-06-05T12:00:01Z",
                "current_period_end": 1_780_661_601_000i64
            }
        });

        assert_eq!(
            json_datetime_at(&json, &["/subscription/expires_at"])
                .unwrap()
                .timestamp(),
            1_780_660_801
        );
        assert_eq!(
            json_datetime_at(&json, &["/subscription/current_period_end"])
                .unwrap()
                .timestamp(),
            1_780_661_601
        );
    }

    #[test]
    fn next_monthly_anniversary_uses_current_or_next_month() {
        let started_at = DateTime::parse_from_rfc3339("2026-03-07T19:57:57Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = DateTime::parse_from_rfc3339("2026-05-31T17:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            next_monthly_anniversary_after(started_at, now)
                .unwrap()
                .to_rfc3339(),
            "2026-06-07T19:57:57+00:00"
        );
    }

    #[test]
    fn monthly_anniversary_clamps_long_months() {
        let started_at = DateTime::parse_from_rfc3339("2026-01-31T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            next_monthly_anniversary_after(started_at, now)
                .unwrap()
                .to_rfc3339(),
            "2026-02-28T12:00:00+00:00"
        );
    }
}
