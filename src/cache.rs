use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::config::{cache_dir, ensure_private_parent, write_private_file};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitWindow {
    pub remaining: Option<u64>,
    pub limit: Option<u64>,
    /// Absolute UTC time when this window resets.
    pub resets_at: Option<DateTime<Utc>>,
}

impl LimitWindow {
    pub fn pct_used(&self) -> Option<f64> {
        match (self.remaining, self.limit) {
            (Some(r), Some(l)) if l > 0 => Some(1.0 - r as f64 / l as f64),
            _ => None,
        }
    }

    pub fn time_until_reset(&self) -> Option<Duration> {
        self.resets_at.map(|r| {
            let d = r - Utc::now();
            if d < Duration::zero() {
                Duration::zero()
            } else {
                d
            }
        })
    }

    pub fn is_exhausted(&self) -> bool {
        self.remaining == Some(0) || self.pct_used().map(|p| p >= 1.0).unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub account_id: String,
    pub plan: Option<String>,
    #[serde(default)]
    pub subscription_expires_at: Option<DateTime<Utc>>,
    /// keyed by dimension name, e.g. "requests", "tokens", "messages"
    pub windows: HashMap<String, LimitWindow>,
    pub fetched_at: DateTime<Utc>,
    pub fetch_error: Option<String>,
}

impl QuotaSnapshot {
    pub fn age(&self) -> Duration {
        Utc::now() - self.fetched_at
    }

    pub fn is_stale(&self, threshold: Duration) -> bool {
        self.age() > threshold
    }

    pub fn time_until_subscription_expiry(&self) -> Option<Duration> {
        self.subscription_expires_at.map(|expires_at| {
            let d = expires_at - Utc::now();
            if d < Duration::zero() {
                Duration::zero()
            } else {
                d
            }
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct QuotaCache {
    pub snapshots: HashMap<String, QuotaSnapshot>,
}

impl QuotaCache {
    fn cache_path() -> std::path::PathBuf {
        cache_dir().join("snapshots.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::cache_path();
        if !path.exists() {
            return Ok(QuotaCache::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading cache at {}", path.display()))?;
        serde_json::from_str(&raw).context("parsing cache")
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::cache_path();
        ensure_private_parent(&path)?;
        let raw = serde_json::to_string_pretty(self)?;
        write_private_file(&path, raw.as_bytes())?;
        Ok(())
    }

    pub fn upsert(&mut self, snapshot: QuotaSnapshot) {
        self.snapshots.insert(snapshot.account_id.clone(), snapshot);
    }

    pub fn get(&self, account_id: &str) -> Option<&QuotaSnapshot> {
        self.snapshots.get(account_id)
    }

    pub fn remove(&mut self, account_id: &str) {
        self.snapshots.remove(account_id);
    }
}

pub fn format_duration(d: Duration) -> String {
    let total_secs = d.num_seconds().max(0);
    let days = total_secs / 86_400;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    if days > 0 {
        let rem_hours = (total_secs % 86_400) / 3600;
        if rem_hours > 0 {
            format!("{}d {}h", days, rem_hours)
        } else {
            format!("{}d", days)
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{}h {}m", hours, mins)
        } else {
            format!("{}h", hours)
        }
    } else if mins > 0 {
        format!("{}m", mins)
    } else {
        format!("{}s", secs)
    }
}

pub fn format_age(d: Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs < 60 {
        format!("{}s ago", secs)
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_used_handles_normal_and_missing_values() {
        let window = LimitWindow {
            remaining: Some(25),
            limit: Some(100),
            resets_at: None,
        };
        assert_eq!(window.pct_used(), Some(0.75));

        let missing_limit = LimitWindow {
            remaining: Some(25),
            limit: None,
            resets_at: None,
        };
        assert_eq!(missing_limit.pct_used(), None);

        let zero_limit = LimitWindow {
            remaining: Some(0),
            limit: Some(0),
            resets_at: None,
        };
        assert_eq!(zero_limit.pct_used(), None);
    }

    #[test]
    fn exhausted_detects_zero_remaining_or_full_usage() {
        let zero_remaining = LimitWindow {
            remaining: Some(0),
            limit: Some(100),
            resets_at: None,
        };
        assert!(zero_remaining.is_exhausted());

        let over_limit = LimitWindow {
            remaining: Some(0),
            limit: Some(0),
            resets_at: None,
        };
        assert!(over_limit.is_exhausted());

        let available = LimitWindow {
            remaining: Some(1),
            limit: Some(100),
            resets_at: None,
        };
        assert!(!available.is_exhausted());
    }

    #[test]
    fn formats_durations_compactly() {
        assert_eq!(format_duration(Duration::seconds(5)), "5s");
        assert_eq!(format_duration(Duration::seconds(90)), "1m");
        assert_eq!(format_duration(Duration::seconds(3600)), "1h");
        assert_eq!(format_duration(Duration::seconds(7500)), "2h 5m");
        assert_eq!(
            format_duration(Duration::hours(167) + Duration::minutes(31)),
            "6d 23h"
        );
    }

    #[test]
    fn formats_cache_age_compactly() {
        assert_eq!(format_age(Duration::seconds(12)), "12s ago");
        assert_eq!(format_age(Duration::minutes(12)), "12m ago");
        assert_eq!(
            format_age(Duration::hours(3) + Duration::minutes(59)),
            "3h ago"
        );
    }
}
