use std::collections::HashMap;

use anyhow::Result;
use chrono::DateTime;
use serde::Deserialize;

use crate::cache::{LimitWindow, QuotaSnapshot};
use crate::config::Account;
use crate::providers::{json_datetime_at, next_monthly_anniversary_after};

const API_BASE: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2023-06-01";
const OAUTH_BETA: &str = "oauth-2025-04-20";

pub async fn fetch(account: &Account) -> QuotaSnapshot {
    match try_fetch(account).await {
        Ok(snap) => snap,
        Err(e) => QuotaSnapshot {
            account_id: account.id.clone(),
            plan: None,
            subscription_expires_at: None,
            windows: HashMap::new(),
            fetched_at: chrono::Utc::now(),
            fetch_error: Some(e.to_string()),
        },
    }
}

async fn try_fetch(account: &Account) -> Result<QuotaSnapshot> {
    let client = reqwest::Client::new();

    if account.credentials.access_token.starts_with("sk-ant-oat") {
        return fetch_oauth_usage(account, &client).await;
    }

    let resp = client
        .get(format!("{}/v1/models", API_BASE))
        .header("x-api-key", &account.credentials.access_token)
        .header("anthropic-version", API_VERSION)
        .send()
        .await?;

    let headers = resp.headers().clone();
    let status = resp.status();

    // Rate limit headers are present even on 401/429, so read body separately.
    let body = resp.text().await.unwrap_or_default();

    let mut windows = HashMap::new();

    let req_limit = header_u64(&headers, "anthropic-ratelimit-requests-limit");
    let req_remaining = header_u64(&headers, "anthropic-ratelimit-requests-remaining");
    let req_reset = header_datetime(&headers, "anthropic-ratelimit-requests-reset");

    if req_limit.is_some() || req_remaining.is_some() {
        windows.insert(
            "requests".to_string(),
            LimitWindow {
                remaining: req_remaining,
                limit: req_limit,
                resets_at: req_reset,
            },
        );
    }

    let tok_limit = header_u64(&headers, "anthropic-ratelimit-tokens-limit");
    let tok_remaining = header_u64(&headers, "anthropic-ratelimit-tokens-remaining");
    let tok_reset = header_datetime(&headers, "anthropic-ratelimit-tokens-reset");

    if tok_limit.is_some() || tok_remaining.is_some() {
        windows.insert(
            "tokens".to_string(),
            LimitWindow {
                remaining: tok_remaining,
                limit: tok_limit,
                resets_at: tok_reset,
            },
        );
    }

    let subscription = detect_subscription(&client, &account.credentials.access_token).await;

    if status.as_u16() == 401 && windows.is_empty() {
        return Err(anyhow::anyhow!("unauthorized (token may need refresh)"));
    }
    if status.as_u16() == 403 && windows.is_empty() {
        return Err(anyhow::anyhow!(
            "forbidden: {}",
            body.chars().take(200).collect::<String>()
        ));
    }

    Ok(QuotaSnapshot {
        account_id: account.id.clone(),
        plan: subscription.plan,
        subscription_expires_at: subscription.expires_at,
        windows,
        fetched_at: chrono::Utc::now(),
        fetch_error: None,
    })
}

#[derive(Deserialize)]
struct OAuthUsageResponse {
    five_hour: Option<OAuthUsageWindow>,
    seven_day: Option<OAuthUsageWindow>,
    seven_day_oauth_apps: Option<OAuthUsageWindow>,
    seven_day_opus: Option<OAuthUsageWindow>,
    seven_day_sonnet: Option<OAuthUsageWindow>,
    seven_day_cowork: Option<OAuthUsageWindow>,
    extra_usage: Option<OAuthExtraUsage>,
}

#[derive(Deserialize)]
struct OAuthProfileResponse {
    organization: Option<OAuthProfileOrganization>,
}

#[derive(Deserialize)]
struct OAuthProfileOrganization {
    organization_type: Option<String>,
}

#[derive(Debug, Default)]
struct SubscriptionInfo {
    plan: Option<String>,
    expires_at: Option<DateTime<chrono::Utc>>,
}

#[derive(Deserialize)]
struct OAuthUsageWindow {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct OAuthExtraUsage {
    is_enabled: bool,
    monthly_limit: Option<f64>,
    used_credits: Option<f64>,
    utilization: Option<f64>,
    currency: Option<String>,
}

async fn fetch_oauth_usage(account: &Account, client: &reqwest::Client) -> Result<QuotaSnapshot> {
    let resp = client
        .get(format!("{}/api/oauth/usage", API_BASE))
        .bearer_auth(&account.credentials.access_token)
        .header("anthropic-beta", OAUTH_BETA)
        .send()
        .await?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "OAuth usage returned {status}: {}",
            body.chars().take(200).collect::<String>()
        );
    }

    let usage: OAuthUsageResponse = serde_json::from_str(&body)?;
    let mut windows = HashMap::new();

    insert_oauth_window(&mut windows, "5h", usage.five_hour);
    insert_oauth_window(&mut windows, "7d", usage.seven_day);
    insert_oauth_window(&mut windows, "oauth apps", usage.seven_day_oauth_apps);
    insert_oauth_window(&mut windows, "opus", usage.seven_day_opus);
    insert_oauth_window(&mut windows, "sonnet", usage.seven_day_sonnet);
    insert_oauth_window(&mut windows, "cowork", usage.seven_day_cowork);

    if let Some(extra) = usage.extra_usage
        && extra.is_enabled
        && let Some(window) = extra_usage_window(&extra)
    {
        let key = extra
            .currency
            .as_deref()
            .map(|currency| format!("credits {currency}"))
            .unwrap_or_else(|| "credits".to_string());
        windows.insert(key, window);
    }

    if windows.is_empty() {
        anyhow::bail!("OAuth usage returned no quota windows");
    }

    let subscription = fetch_oauth_subscription(client, &account.credentials.access_token).await;

    Ok(QuotaSnapshot {
        account_id: account.id.clone(),
        plan: subscription.plan,
        subscription_expires_at: subscription.expires_at,
        windows,
        fetched_at: chrono::Utc::now(),
        fetch_error: None,
    })
}

async fn fetch_oauth_subscription(client: &reqwest::Client, token: &str) -> SubscriptionInfo {
    let resp = client
        .get(format!("{}/api/oauth/profile", API_BASE))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .send()
        .await
        .ok();

    let Some(resp) = resp else {
        return SubscriptionInfo::default();
    };

    if !resp.status().is_success() {
        return SubscriptionInfo::default();
    }

    let json: serde_json::Value = match resp.json().await {
        Ok(json) => json,
        Err(_) => return SubscriptionInfo::default(),
    };

    let plan = serde_json::from_value(json.clone())
        .ok()
        .and_then(plan_from_organization_type);

    SubscriptionInfo {
        plan,
        expires_at: subscription_expires_at_from_json(&json),
    }
}

fn plan_from_organization_type(profile: OAuthProfileResponse) -> Option<String> {
    profile
        .organization?
        .organization_type
        .as_deref()
        .and_then(subscription_from_organization_type)
        .map(str::to_string)
}

fn subscription_from_organization_type(raw: &str) -> Option<&'static str> {
    match raw {
        "claude_max" => Some("max"),
        "claude_pro" => Some("pro"),
        "claude_enterprise" => Some("enterprise"),
        "claude_team" => Some("team"),
        _ => None,
    }
}

fn insert_oauth_window(
    windows: &mut HashMap<String, LimitWindow>,
    name: &str,
    source: Option<OAuthUsageWindow>,
) {
    if let Some(window) = source.and_then(oauth_usage_window) {
        windows.insert(name.to_string(), window);
    }
}

fn oauth_usage_window(source: OAuthUsageWindow) -> Option<LimitWindow> {
    let used = source.utilization?.clamp(0.0, 100.0);
    let remaining = (100.0 - used).round() as u64;
    let resets_at = source
        .resets_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    Some(LimitWindow {
        remaining: Some(remaining),
        limit: Some(100),
        resets_at,
    })
}

fn extra_usage_window(source: &OAuthExtraUsage) -> Option<LimitWindow> {
    let limit = source.monthly_limit?;
    let used = source
        .used_credits
        .or_else(|| source.utilization.map(|pct| limit * pct / 100.0))
        .unwrap_or(0.0);
    let remaining = (limit - used).max(0.0).round() as u64;

    Some(LimitWindow {
        remaining: Some(remaining),
        limit: Some(limit.round() as u64),
        resets_at: None,
    })
}

async fn detect_subscription(client: &reqwest::Client, token: &str) -> SubscriptionInfo {
    let resp = client
        .get(format!("{}/v1/organizations/me", API_BASE))
        .header("x-api-key", token)
        .header("anthropic-version", API_VERSION)
        .send()
        .await
        .ok();

    let Some(resp) = resp else {
        return SubscriptionInfo::default();
    };

    if !resp.status().is_success() {
        return SubscriptionInfo::default();
    }

    let json: serde_json::Value = match resp.json().await {
        Ok(json) => json,
        Err(_) => return SubscriptionInfo::default(),
    };

    let plan = json
        .get("billing_tier")
        .or_else(|| json.get("plan"))
        .or_else(|| json.get("tier"))
        .or_else(|| json.get("subscription_plan"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    SubscriptionInfo {
        plan,
        expires_at: subscription_expires_at_from_json(&json),
    }
}

fn subscription_expires_at_from_json(json: &serde_json::Value) -> Option<DateTime<chrono::Utc>> {
    subscription_expires_at_from_json_at(json, chrono::Utc::now())
}

fn subscription_expires_at_from_json_at(
    json: &serde_json::Value,
    now: DateTime<chrono::Utc>,
) -> Option<DateTime<chrono::Utc>> {
    let direct = json_datetime_at(
        json,
        &[
            "/organization/subscription/expires_at",
            "/organization/subscription/expiresAt",
            "/organization/subscription/ends_at",
            "/organization/subscription/current_period_end",
            "/organization/subscription/currentPeriodEnd",
            "/organization/subscription/renewal_at",
            "/organization/subscription/renewalAt",
            "/organization/subscription_expires_at",
            "/organization/subscription_expiration",
            "/organization/current_period_end",
            "/subscription/expires_at",
            "/subscription/expiresAt",
            "/subscription/ends_at",
            "/subscription/current_period_end",
            "/subscription/currentPeriodEnd",
            "/subscription/renewal_at",
            "/subscription/renewalAt",
            "/billing/subscription/expires_at",
            "/billing/subscription/current_period_end",
            "/subscription_expires_at",
            "/subscription_expires",
            "/subscription_expiration",
            "/subscription_ends_at",
            "/expires_at",
            "/expiresAt",
            "/current_period_end",
            "/currentPeriodEnd",
            "/renewal_at",
            "/renewalAt",
        ],
    );

    direct.or_else(|| inferred_monthly_subscription_expiry(json, now))
}

fn inferred_monthly_subscription_expiry(
    json: &serde_json::Value,
    now: DateTime<chrono::Utc>,
) -> Option<DateTime<chrono::Utc>> {
    let is_active = json
        .pointer("/organization/subscription_status")
        .and_then(|v| v.as_str())
        .map(|status| status.eq_ignore_ascii_case("active"))
        .unwrap_or(false);
    if !is_active {
        return None;
    }

    let created_at = json_datetime_at(
        json,
        &[
            "/organization/subscription_created_at",
            "/organization/subscription/created_at",
            "/organization/subscription/createdAt",
            "/subscription_created_at",
            "/subscription/created_at",
            "/subscription/createdAt",
        ],
    )?;

    next_monthly_anniversary_after(created_at, now)
}

fn header_u64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
}

fn header_datetime(
    headers: &reqwest::header::HeaderMap,
    name: &str,
) -> Option<DateTime<chrono::Utc>> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_oauth_organization_types_to_subscription_names() {
        assert_eq!(
            subscription_from_organization_type("claude_pro"),
            Some("pro")
        );
        assert_eq!(
            subscription_from_organization_type("claude_max"),
            Some("max")
        );
        assert_eq!(
            subscription_from_organization_type("claude_team"),
            Some("team")
        );
        assert_eq!(
            subscription_from_organization_type("claude_enterprise"),
            Some("enterprise")
        );
        assert_eq!(subscription_from_organization_type("unknown"), None);
    }

    #[test]
    fn oauth_usage_window_converts_utilization_to_remaining_percent() {
        let window = oauth_usage_window(OAuthUsageWindow {
            utilization: Some(43.4),
            resets_at: Some("2026-06-05T12:00:01Z".to_string()),
        })
        .expect("window");

        assert_eq!(window.remaining, Some(57));
        assert_eq!(window.limit, Some(100));
        assert!(window.resets_at.is_some());
    }

    #[test]
    fn oauth_usage_window_clamps_utilization() {
        let overused = oauth_usage_window(OAuthUsageWindow {
            utilization: Some(120.0),
            resets_at: None,
        })
        .expect("window");
        let negative = oauth_usage_window(OAuthUsageWindow {
            utilization: Some(-12.0),
            resets_at: None,
        })
        .expect("window");

        assert_eq!(overused.remaining, Some(0));
        assert_eq!(negative.remaining, Some(100));
    }

    #[test]
    fn extra_usage_window_uses_monthly_credits() {
        let window = extra_usage_window(&OAuthExtraUsage {
            is_enabled: true,
            monthly_limit: Some(5_700.0),
            used_credits: Some(4_068.0),
            utilization: None,
            currency: Some("EUR".to_string()),
        })
        .expect("window");

        assert_eq!(window.remaining, Some(1_632));
        assert_eq!(window.limit, Some(5_700));
        assert_eq!(window.resets_at, None);
    }

    #[test]
    fn extra_usage_window_can_derive_used_from_utilization() {
        let window = extra_usage_window(&OAuthExtraUsage {
            is_enabled: true,
            monthly_limit: Some(1_000.0),
            used_credits: None,
            utilization: Some(25.0),
            currency: None,
        })
        .expect("window");

        assert_eq!(window.remaining, Some(750));
        assert_eq!(window.limit, Some(1_000));
    }

    #[test]
    fn parses_anthropic_rate_limit_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("limit", "500".parse().unwrap());
        headers.insert("reset", "2026-06-05T12:00:01Z".parse().unwrap());

        assert_eq!(header_u64(&headers, "limit"), Some(500));
        assert!(header_datetime(&headers, "reset").is_some());
        assert_eq!(header_u64(&headers, "missing"), None);
    }

    #[test]
    fn subscription_expiry_reads_profile_shapes() {
        let json = serde_json::json!({
            "organization": {
                "subscription": {
                    "expires_at": "2026-06-05T12:00:01Z"
                }
            }
        });

        assert_eq!(
            subscription_expires_at_from_json(&json)
                .unwrap()
                .timestamp(),
            1_780_660_801
        );
    }

    #[test]
    fn subscription_expiry_infers_monthly_renewal_from_created_at() {
        let json = serde_json::json!({
            "organization": {
                "subscription_status": "active",
                "subscription_created_at": "2026-03-07T19:57:57.894721Z"
            }
        });
        let now = DateTime::parse_from_rfc3339("2026-05-31T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        assert_eq!(
            subscription_expires_at_from_json_at(&json, now)
                .unwrap()
                .to_rfc3339(),
            "2026-06-07T19:57:57+00:00"
        );
    }
}
