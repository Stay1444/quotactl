use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, Duration};
use serde::Deserialize;

use crate::cache::{LimitWindow, QuotaSnapshot};
use crate::config::Account;

const CHATGPT_BASE: &str = "https://chatgpt.com";
const API_BASE: &str = "https://api.openai.com";

pub async fn fetch(account: &Account) -> QuotaSnapshot {
    match try_fetch(account).await {
        Ok(snap) => snap,
        Err(e) => QuotaSnapshot {
            account_id: account.id.clone(),
            plan: None,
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

async fn try_fetch(account: &Account) -> Result<QuotaSnapshot> {
    let client = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 quotactl/0.1")
        .build()?;

    let mut windows = HashMap::new();
    let mut plan: Option<String> = None;
    let mut failures = Vec::new();

    match fetch_wham(&client, account).await {
        Ok(wham) => {
            plan = wham.plan_type.or(wham.plan).or(wham.subscription);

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
        plan = fetch_subscription_plan(&client, account).await;
    }

    if windows.is_empty() && plan.is_none() {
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
        windows,
        fetched_at: chrono::Utc::now(),
        fetch_error: None,
    })
}

async fn fetch_wham(client: &reqwest::Client, account: &Account) -> Result<WhamUsageResponse> {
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
    Ok(resp.json::<WhamUsageResponse>().await?)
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

async fn fetch_subscription_plan(client: &reqwest::Client, account: &Account) -> Option<String> {
    let resp = client
        .get(format!("{}/backend-api/me", CHATGPT_BASE))
        .bearer_auth(&account.credentials.access_token)
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let json: serde_json::Value = resp.json().await.ok()?;

    json.pointer("/subscription/plan/id")
        .or_else(|| json.pointer("/plan"))
        .or_else(|| json.pointer("/subscription_plan"))
        .or_else(|| json.pointer("/account_plan/name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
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
}
