use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, Duration};
use serde::Deserialize;

use crate::cache::{LimitWindow, QuotaSnapshot};
use crate::config::Account;
use crate::providers::json_datetime_at;

const CHATGPT_BASE: &str = "https://chatgpt.com";
const API_BASE: &str = "https://api.openai.com";
const ACCOUNT_CHECK_PATH: &str = "/backend-api/accounts/check/v4-2023-04-27";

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

#[derive(Deserialize, Debug)]
struct WhamUsageResponse {
    // Field names are best-effort guesses from the undocumented WHAM backend.
    // All fields are optional so a schema change degrades gracefully.
    message_cap: Option<u64>,
    messages_remaining: Option<u64>,
    #[serde(alias = "window_seconds")]
    reset_seconds: Option<u64>,
    reset_at: Option<String>,
    plan_type: Option<String>,
    plan: Option<String>,
    #[serde(alias = "subscription_plan")]
    subscription: Option<String>,
    rate_limit: Option<WhamRateLimit>,
}

#[derive(Deserialize, Debug)]
struct WhamRateLimit {
    primary_window: Option<WhamRateLimitWindow>,
    secondary_window: Option<WhamRateLimitWindow>,
}

#[derive(Deserialize, Debug)]
struct WhamRateLimitWindow {
    used_percent: Option<f64>,
    reset_after_seconds: Option<u64>,
    reset_at: Option<i64>,
}

#[derive(Debug, Default)]
struct SubscriptionInfo {
    plan: Option<String>,
    expires_at: Option<DateTime<chrono::Utc>>,
}

async fn try_fetch(account: &Account) -> Result<QuotaSnapshot> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 quotactl/0.1")
        .build()?;

    let mut windows = HashMap::new();
    let mut plan: Option<String> = None;
    let mut subscription_expires_at: Option<DateTime<chrono::Utc>> = None;
    let mut failures = Vec::new();

    match fetch_wham(&client, account).await {
        Ok((wham, wham_subscription_expires_at)) => {
            plan = wham.plan_type.or(wham.plan).or(wham.subscription);
            subscription_expires_at = wham_subscription_expires_at;

            let resets_at = wham
                .reset_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .or_else(|| {
                    wham.reset_seconds
                        .map(|secs| chrono::Utc::now() + Duration::seconds(secs as i64))
                });

            if wham.message_cap.is_some() || wham.messages_remaining.is_some() {
                windows.insert(
                    "messages".to_string(),
                    LimitWindow {
                        remaining: wham.messages_remaining,
                        limit: wham.message_cap,
                        resets_at,
                    },
                );
            }

            if let Some(rate_limit) = wham.rate_limit {
                if let Some(window) = rate_limit
                    .primary_window
                    .and_then(limit_window_from_percent)
                {
                    windows.insert("messages".to_string(), window);
                }
                if let Some(window) = rate_limit
                    .secondary_window
                    .and_then(limit_window_from_percent)
                {
                    windows.insert("weekly".to_string(), window);
                }
            }
        }
        Err(e) => failures.push(format!("WHAM usage: {e}")),
    }

    if windows.is_empty() {
        match fetch_api_limits(&client, account).await {
            Ok((req_win, tok_win, detected_plan)) => {
                if let Some(w) = req_win {
                    windows.insert("requests".to_string(), w);
                }
                if let Some(w) = tok_win {
                    windows.insert("tokens".to_string(), w);
                }
                if plan.is_none() {
                    plan = detected_plan;
                }
            }
            Err(e) => failures.push(format!("API limits: {e}")),
        }
    }

    if plan.is_none() {
        let subscription = fetch_subscription_info(&client, account).await;
        plan = subscription.plan;
        subscription_expires_at = subscription_expires_at.or(subscription.expires_at);
    } else if subscription_expires_at.is_none() {
        subscription_expires_at = fetch_subscription_info(&client, account).await.expires_at;
    }

    if windows.is_empty() && plan.is_none() && subscription_expires_at.is_none() {
        anyhow::bail!(
            "no quota data returned{}",
            if failures.is_empty() {
                String::new()
            } else {
                format!(" ({})", failures.join("; "))
            }
        );
    }

    Ok(QuotaSnapshot {
        account_id: account.id.clone(),
        plan,
        subscription_expires_at,
        windows,
        fetched_at: chrono::Utc::now(),
        fetch_error: None,
    })
}

async fn fetch_wham(
    client: &reqwest::Client,
    account: &Account,
) -> Result<(WhamUsageResponse, Option<DateTime<chrono::Utc>>)> {
    let mut req = client
        .get(format!("{}/backend-api/wham/usage", CHATGPT_BASE))
        .bearer_auth(&account.credentials.access_token);

    if let Some(account_id) = &account.credentials.account_id
        && !account_id.contains('|')
    {
        req = req.header("ChatGPT-Account-Id", account_id);
    }

    let resp = req.send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(
            "returned {status}: {}",
            body.chars().take(200).collect::<String>()
        );
    }
    let json: serde_json::Value = resp.json().await?;
    let subscription_expires_at = subscription_expires_at_from_json(&json);
    Ok((serde_json::from_value(json)?, subscription_expires_at))
}

async fn fetch_api_limits(
    client: &reqwest::Client,
    account: &Account,
) -> Result<(Option<LimitWindow>, Option<LimitWindow>, Option<String>)> {
    let resp = client
        .get(format!("{}/v1/models", API_BASE))
        .bearer_auth(&account.credentials.access_token)
        .send()
        .await?;

    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        anyhow::bail!(
            "returned {status}: {}",
            body.chars().take(200).collect::<String>()
        );
    }

    let req_win = build_window(
        &headers,
        "x-ratelimit-limit-requests",
        "x-ratelimit-remaining-requests",
        "x-ratelimit-reset-requests",
    );
    let tok_win = build_window(
        &headers,
        "x-ratelimit-limit-tokens",
        "x-ratelimit-remaining-tokens",
        "x-ratelimit-reset-tokens",
    );

    Ok((req_win, tok_win, None))
}

fn limit_window_from_percent(window: WhamRateLimitWindow) -> Option<LimitWindow> {
    let used = window.used_percent?.clamp(0.0, 100.0);
    let remaining = (100.0 - used).round() as u64;
    let resets_at = window
        .reset_at
        .and_then(|ts| DateTime::from_timestamp(ts, 0))
        .or_else(|| {
            window
                .reset_after_seconds
                .map(|secs| chrono::Utc::now() + Duration::seconds(secs as i64))
        });

    Some(LimitWindow {
        remaining: Some(remaining),
        limit: Some(100),
        resets_at,
    })
}

async fn fetch_subscription_info(client: &reqwest::Client, account: &Account) -> SubscriptionInfo {
    if let Some(info) = fetch_account_check_subscription_info(client, account).await {
        return info;
    }

    let resp = client
        .get(format!("{}/backend-api/me", CHATGPT_BASE))
        .bearer_auth(&account.credentials.access_token)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Referer", CHATGPT_BASE)
        .header("Origin", CHATGPT_BASE)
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
        .pointer("/subscription/plan/id")
        .or_else(|| json.pointer("/plan"))
        .or_else(|| json.pointer("/subscription_plan"))
        .or_else(|| json.pointer("/account_plan/name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    SubscriptionInfo {
        plan,
        expires_at: subscription_expires_at_from_json(&json),
    }
}

async fn fetch_account_check_subscription_info(
    client: &reqwest::Client,
    account: &Account,
) -> Option<SubscriptionInfo> {
    let resp = client
        .get(format!("{CHATGPT_BASE}{ACCOUNT_CHECK_PATH}"))
        .bearer_auth(&account.credentials.access_token)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Referer", CHATGPT_BASE)
        .header("Origin", CHATGPT_BASE)
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let json: serde_json::Value = resp.json().await.ok()?;
    Some(account_check_subscription_info(
        &json,
        account.credentials.account_id.as_deref(),
    ))
}

fn account_check_subscription_info(
    json: &serde_json::Value,
    account_id: Option<&str>,
) -> SubscriptionInfo {
    let account = account_id
        .and_then(|id| {
            json.pointer("/accounts")
                .and_then(|accounts| accounts.get(id))
        })
        .or_else(|| json.pointer("/accounts/default"))
        .or_else(|| {
            json.pointer("/accounts")
                .and_then(|accounts| accounts.as_object())
                .and_then(|accounts| accounts.values().next())
        })
        .unwrap_or(json);

    let plan = account
        .pointer("/account/plan_type")
        .or_else(|| account.pointer("/entitlement/subscription_plan"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let expires_at = if plan
        .as_deref()
        .map(|plan| plan.to_lowercase().contains("free"))
        .unwrap_or(false)
    {
        None
    } else {
        subscription_expires_at_from_json(account)
    };

    SubscriptionInfo { plan, expires_at }
}

fn subscription_expires_at_from_json(json: &serde_json::Value) -> Option<DateTime<chrono::Utc>> {
    json_datetime_at(
        json,
        &[
            "/entitlement/expires_at",
            "/entitlement/expiresAt",
            "/entitlement/renews_at",
            "/entitlement/renewsAt",
            "/entitlement/cancels_at",
            "/entitlement/cancelsAt",
            "/subscription/expires_at",
            "/subscription/expiresAt",
            "/subscription/expires",
            "/subscription/ends_at",
            "/subscription/endsAt",
            "/subscription/current_period_end",
            "/subscription/currentPeriodEnd",
            "/subscription/period_end",
            "/subscription/periodEnd",
            "/subscription/renewal_at",
            "/subscription/renewalAt",
            "/account/subscription/expires_at",
            "/account/subscription/current_period_end",
            "/account_plan/expires_at",
            "/account_plan/current_period_end",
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
    )
}

fn build_window(
    headers: &reqwest::header::HeaderMap,
    limit_key: &str,
    remaining_key: &str,
    reset_key: &str,
) -> Option<LimitWindow> {
    let limit = header_u64(headers, limit_key);
    let remaining = header_u64(headers, remaining_key);
    let resets_at = header_reset_datetime(headers, reset_key);

    if limit.is_some() || remaining.is_some() {
        Some(LimitWindow {
            remaining,
            limit,
            resets_at,
        })
    } else {
        None
    }
}

fn header_u64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
}

// OpenAI reset headers are either RFC3339 or a duration string like "1m30s".
fn header_reset_datetime(
    headers: &reqwest::header::HeaderMap,
    name: &str,
) -> Option<DateTime<chrono::Utc>> {
    let raw = headers.get(name)?.to_str().ok()?;

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&chrono::Utc));
    }

    let secs = parse_duration_str(raw)?;
    Some(chrono::Utc::now() + Duration::seconds(secs as i64))
}

fn parse_duration_str(s: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut num = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else {
            if num.is_empty() {
                return None;
            }
            let n: u64 = num.parse().ok()?;
            num.clear();
            match ch {
                'h' => total += n * 3600,
                'm' => total += n * 60,
                's' => total += n,
                _ => return None,
            }
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_reset_duration_headers() {
        assert_eq!(parse_duration_str("45s"), Some(45));
        assert_eq!(parse_duration_str("1m30s"), Some(90));
        assert_eq!(parse_duration_str("2h5m"), Some(7_500));
    }

    #[test]
    fn rejects_malformed_duration_headers() {
        assert_eq!(parse_duration_str("soon"), None);
        assert_eq!(parse_duration_str("1x"), None);
        assert_eq!(parse_duration_str("10"), None);
    }

    #[test]
    fn rate_limit_percent_window_maps_to_remaining_and_reset() {
        let window = limit_window_from_percent(WhamRateLimitWindow {
            used_percent: Some(12.4),
            reset_after_seconds: Some(60),
            reset_at: None,
        })
        .expect("window");

        assert_eq!(window.remaining, Some(88));
        assert_eq!(window.limit, Some(100));
        assert!(window.resets_at.is_some());
    }

    #[test]
    fn rate_limit_percent_window_clamps_usage() {
        let overused = limit_window_from_percent(WhamRateLimitWindow {
            used_percent: Some(150.0),
            reset_after_seconds: None,
            reset_at: None,
        })
        .expect("window");
        let negative = limit_window_from_percent(WhamRateLimitWindow {
            used_percent: Some(-10.0),
            reset_after_seconds: None,
            reset_at: None,
        })
        .expect("window");

        assert_eq!(overused.remaining, Some(0));
        assert_eq!(negative.remaining, Some(100));
    }

    #[test]
    fn build_window_reads_limit_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("limit", "100".parse().unwrap());
        headers.insert("remaining", "42".parse().unwrap());
        headers.insert("reset", "1h30m".parse().unwrap());

        let window = build_window(&headers, "limit", "remaining", "reset").expect("window");

        assert_eq!(window.limit, Some(100));
        assert_eq!(window.remaining, Some(42));
        assert!(window.resets_at.is_some());
    }

    #[test]
    fn subscription_expiry_reads_common_backend_shapes() {
        let json = serde_json::json!({
            "subscription": {
                "plan": { "id": "plus" },
                "current_period_end": "2026-06-05T12:00:01Z"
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
    fn account_check_subscription_info_reads_entitlement_expiry() {
        let json = serde_json::json!({
            "accounts": {
                "acct_1": {
                    "account": {
                        "plan_type": "plus"
                    },
                    "entitlement": {
                        "subscription_plan": "chatgptplusplan",
                        "expires_at": "2026-06-04T19:08:39+00:00",
                        "renews_at": "2026-06-04T13:08:39+00:00"
                    }
                },
                "default": {
                    "account": {
                        "plan_type": "free"
                    }
                }
            }
        });

        let info = account_check_subscription_info(&json, Some("acct_1"));

        assert_eq!(info.plan.as_deref(), Some("plus"));
        assert_eq!(info.expires_at.unwrap().timestamp(), 1_780_600_119);
    }

    #[test]
    fn account_check_subscription_info_ignores_free_entitlement_expiry() {
        let json = serde_json::json!({
            "accounts": {
                "default": {
                    "account": {
                        "plan_type": "free"
                    },
                    "entitlement": {
                        "expires_at": "2026-05-30T15:42:34+00:00"
                    }
                }
            }
        });

        let info = account_check_subscription_info(&json, None);

        assert_eq!(info.plan.as_deref(), Some("free"));
        assert_eq!(info.expires_at, None);
    }
}
