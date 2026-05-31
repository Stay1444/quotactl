use chrono::Duration;
use owo_colors::{OwoColorize, Style};

use crate::cache::{LimitWindow, QuotaSnapshot, format_age, format_duration};
use crate::config::{Account, Provider};
use crate::providers::UsageProvider;

const BAR_WIDTH: usize = 18;

pub fn print_dashboard(
    snapshots: &[(Account, Option<&QuotaSnapshot>)],
    cache_age: Option<Duration>,
) {
    let count = snapshots.len();
    let age_str = cache_age
        .map(format_age)
        .unwrap_or_else(|| "just now".to_string());

    println!();
    print!("  {} ", "◆ quotactl".bold());
    print!(
        " ·  {} account{}  ",
        count,
        if count == 1 { "" } else { "s" }
    );
    print!(" ·  cached {}", age_str.dimmed());
    println!();
    println!();

    let mut providers = Vec::new();
    for (account, _) in snapshots {
        if !providers.contains(&account.provider) {
            providers.push(account.provider.clone());
        }
    }

    for provider in providers {
        print_section_header(&provider);

        let mut rows: Vec<&(Account, Option<&QuotaSnapshot>)> = snapshots
            .iter()
            .filter(|(account, _)| account.provider == provider)
            .collect();
        // Most actionable first: available now → available soon → weekly
        // cooldown → free → no data.
        rows.sort_by(|a, b| {
            account_load(&a.1)
                .partial_cmp(&account_load(&b.1))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        for (i, (account, snap)) in rows.into_iter().enumerate() {
            if i > 0 {
                println!();
            }
            print_account_row(account, snap);
        }
        println!();
    }

    println!(
        "  {}",
        "quotactl refresh  to force sync  ·  quotactl add  to add account".dimmed()
    );
    println!();
}

fn print_section_header(provider: &Provider) {
    let line = "─".repeat(64);
    println!(
        "  {} {} {}",
        provider.glyph().bold(),
        provider.display_name().bold(),
        line.dimmed()
    );
    println!();
}

fn print_account_row(account: &Account, snap: &Option<&QuotaSnapshot>) {
    let label = format!("{:<16}", account.label);
    let ident = account_identifier(account);

    match snap {
        None => {
            println!(
                "  {} {}  {}  {} {}",
                "○".dimmed(),
                label.bold(),
                ident.dimmed(),
                "·".dimmed(),
                "no data yet".dimmed()
            );
        }

        Some(snap) if snap.fetch_error.is_some() => {
            let err = snap.fetch_error.as_deref().unwrap_or("unknown error");
            println!(
                "  {} {}  {}  {} {} {}",
                "●".red(),
                label.bold(),
                ident.dimmed(),
                "·".dimmed(),
                "error:".red().bold(),
                err.red()
            );
        }

        Some(snap) => {
            let (dot, dot_style) = status_indicator(snap);
            let plan = snap
                .plan
                .as_deref()
                .map(pretty_plan)
                .unwrap_or_else(|| "plan unknown".to_string());
            let subscription_expiry = render_subscription_expiry(snap);

            println!(
                "  {} {}  {}  {} {}  {} {}",
                dot.style(dot_style),
                label.bold(),
                ident.dimmed(),
                "·".dimmed(),
                plan.dimmed(),
                "·".dimmed(),
                subscription_expiry
            );

            let windows = ordered_windows(snap);
            if windows.is_empty() {
                println!("    {}", "no quota data".dimmed());
            } else {
                let last = windows.len() - 1;
                for (i, (name, window)) in windows.iter().enumerate() {
                    let connector = if i == last { "└─" } else { "├─" };
                    println!(
                        "    {} {:<10}  {}  {:<13}  {}",
                        connector.dimmed(),
                        window_label(name).dimmed(),
                        render_usage(window),
                        render_remaining(window),
                        render_reset(window)
                    );
                }
            }
        }
    }
}

/// Cooldowns at or under this are treated as "available soon" (e.g. 5h
/// windows); longer ones are weekly-scale lockouts.
const SOON_THRESHOLD_SECS: i64 = 24 * 3600;

/// Sort key grouping accounts into actionability tiers, then ordering within
/// each tier. Lower compares first:
///   0 available now    → least-used first (most headroom)
///   1 available soon   → shortest cooldown first
///   2 weekly cooldown  → shortest cooldown first
///   3 free plan        → can't run tools here, so sink below paid accounts
///   4 no data / error  → bottom
fn account_load(snap: &Option<&QuotaSnapshot>) -> (u8, f64, i64) {
    let Some(s) = snap else {
        return (4, 0.0, 0);
    };
    if s.fetch_error.is_some() {
        return (4, 0.0, 0);
    }

    let max_pct = s
        .windows
        .values()
        .filter_map(|w| w.pct_used())
        .fold(0.0_f64, f64::max);

    let is_free = s
        .plan
        .as_deref()
        .map(|p| p.to_lowercase().contains("free"))
        .unwrap_or(false);
    if is_free {
        return (3, max_pct, 0);
    }

    // Available again only once every exhausted window has reset, so the
    // binding cooldown is the longest reset among exhausted windows.
    let cooldown = s
        .windows
        .values()
        .filter(|w| w.is_exhausted())
        .map(|w| w.time_until_reset().map(|d| d.num_seconds()).unwrap_or(0))
        .max();

    match cooldown {
        None => (0, max_pct, 0),
        Some(c) if c <= SOON_THRESHOLD_SECS => (1, 0.0, c),
        Some(c) => (2, 0.0, c),
    }
}

/// Account-level health glyph: green when comfortable, yellow when getting
/// full, red when any window is maxed out.
fn status_indicator(snap: &QuotaSnapshot) -> (&'static str, Style) {
    if snap.windows.values().any(|w| w.is_exhausted()) {
        return ("●", Style::new().red());
    }
    let max_pct = snap
        .windows
        .values()
        .filter_map(|w| w.pct_used())
        .fold(0.0_f64, f64::max);
    if max_pct >= 0.85 {
        ("●", Style::new().red())
    } else if max_pct >= 0.60 {
        ("●", Style::new().yellow())
    } else {
        ("●", Style::new().green())
    }
}

fn account_identifier(account: &Account) -> String {
    account
        .credentials
        .email
        .clone()
        .or_else(|| {
            account
                .credentials
                .account_id
                .as_deref()
                .map(short_identifier)
        })
        .unwrap_or_else(|| short_identifier(&account.id))
}

fn short_identifier(value: &str) -> String {
    if value.len() <= 24 {
        value.to_string()
    } else {
        format!("{}…{}", &value[..12], &value[value.len() - 8..])
    }
}

fn ordered_windows(snap: &QuotaSnapshot) -> Vec<(&str, &LimitWindow)> {
    let mut out = Vec::new();
    let preferred = [
        "messages",
        "5h",
        "7d",
        "weekly",
        "requests",
        "tokens",
        "oauth apps",
        "opus",
        "sonnet",
        "cowork",
    ];

    for key in preferred {
        if let Some(window) = snap.windows.get(key) {
            out.push((key, window));
        }
    }

    let mut rest: Vec<_> = snap
        .windows
        .iter()
        .filter(|(key, _)| !preferred.contains(&key.as_str()))
        .map(|(key, window)| (key.as_str(), window))
        .collect();
    rest.sort_by_key(|(key, _)| *key);
    out.extend(rest);
    out
}

fn render_meter(w: &LimitWindow) -> String {
    let pct = w.pct_used().unwrap_or(0.0).clamp(0.0, 1.0);
    let filled = (pct * BAR_WIDTH as f64).round() as usize;
    let empty = BAR_WIDTH - filled;

    let bar: String = "█".repeat(filled) + &"░".repeat(empty);
    bar.style(usage_style(pct)).to_string()
}

fn render_usage(w: &LimitWindow) -> String {
    let pct = w.pct_used().unwrap_or(0.0).clamp(0.0, 1.0);
    let pct_text = format!("{:>3}%", (pct * 100.0).round() as u64);
    format!(
        "{}  {}",
        render_meter(w),
        pct_text.style(usage_style(pct)).bold()
    )
}

fn render_remaining(w: &LimitWindow) -> String {
    match (w.remaining, w.limit) {
        (Some(r), Some(l)) => format!("{}/{} left", fmt_num(r), fmt_num(l)),
        (Some(r), None) => format!("{} left", fmt_num(r)),
        _ => "unknown left".dimmed().to_string(),
    }
}

fn render_reset(w: &LimitWindow) -> String {
    let reset = w.time_until_reset();
    let exhausted = w.is_exhausted();

    match (exhausted, reset) {
        (true, Some(d)) if d.num_seconds() > 0 => {
            format!(
                "{} {} {}",
                "limited".red().bold(),
                "↻".dimmed(),
                format_duration(d).yellow()
            )
        }
        (true, _) => "limited".red().bold().to_string(),
        (_, Some(d)) if d.num_seconds() == 0 => "ready".green().to_string(),
        (_, Some(d)) => format!("{} {}", "↻".dimmed(), format_duration(d).cyan()),
        (_, None) => "—".dimmed().to_string(),
    }
}

fn render_subscription_expiry(snap: &QuotaSnapshot) -> String {
    if snap
        .plan
        .as_deref()
        .map(|plan| plan.to_lowercase().contains("free"))
        .unwrap_or(false)
    {
        return "no subscription".dimmed().to_string();
    }

    match snap.time_until_subscription_expiry() {
        Some(d) if d.num_seconds() == 0 => "expired".red().bold().to_string(),
        Some(d) => format!("expires in {}", format_duration(d))
            .cyan()
            .to_string(),
        None => "expiry unknown".dimmed().to_string(),
    }
}

fn window_label(name: &str) -> &str {
    match name {
        "5h" => "5h",
        "7d" | "weekly" => "weekly",
        "oauth apps" => "oauth apps",
        "credits" => "credits",
        other if other.starts_with("credits ") => "credits",
        other => other,
    }
}

fn usage_style(pct: f64) -> Style {
    if pct >= 0.85 {
        Style::new().red()
    } else if pct >= 0.60 {
        Style::new().yellow()
    } else {
        Style::new().green()
    }
}

fn pretty_plan(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("max_5") || lower.contains("max5") {
        "Max 5×".to_string()
    } else if lower.contains("max") {
        "Max 1×".to_string()
    } else if lower.contains("pro_plus") || lower.contains("pro+") {
        "Pro+".to_string()
    } else if lower.contains("pro") {
        "Pro".to_string()
    } else if lower.contains("plus") {
        "Plus".to_string()
    } else if lower.contains("team") {
        "Team".to_string()
    } else if lower.contains("enterprise") {
        "Enterprise".to_string()
    } else if lower.contains("free") {
        "Free".to_string()
    } else {
        // Title-case the raw value
        let mut chars = raw.chars();
        match chars.next() {
            None => String::new(),
            Some(c) => c.to_uppercase().to_string() + chars.as_str(),
        }
    }
}

fn fmt_num(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

pub fn print_list(accounts: &[Account]) {
    if accounts.is_empty() {
        println!();
        println!("  No accounts configured.");
        println!();
        println!("  {}  quotactl add anthropic", "→".dimmed());
        println!("  {}  quotactl add openai", "→".dimmed());
        println!();
        return;
    }

    println!();
    println!(
        "  {:<4}  {:<16}  {:<10}  Identifier",
        "#", "Label", "Provider"
    );
    println!(
        "  {}  {}  {}  {}",
        "─".repeat(4),
        "─".repeat(16),
        "─".repeat(10),
        "─".repeat(36)
    );

    for (i, account) in accounts.iter().enumerate() {
        println!(
            "  {:<4}  {:<16}  {:<10}  {}",
            i + 1,
            account.label.bold().to_string(),
            account.provider.display_name(),
            account_identifier(account).dimmed()
        );
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Credentials;
    use std::collections::HashMap;

    fn account_with_identity(email: Option<&str>, account_id: Option<&str>) -> Account {
        Account {
            id: "oai-fallback-account-id-1234567890".to_string(),
            provider: Provider::OpenAI,
            label: "chatgpt".to_string(),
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
    fn pretty_plan_normalizes_common_names() {
        assert_eq!(pretty_plan("plus"), "Plus");
        assert_eq!(pretty_plan("chatgpt_pro"), "Pro");
        assert_eq!(pretty_plan("pro_plus"), "Pro+");
        assert_eq!(pretty_plan("max"), "Max 1×");
        assert_eq!(pretty_plan("max5x"), "Max 5×");
        assert_eq!(pretty_plan("enterprise"), "Enterprise");
    }

    #[test]
    fn pretty_plan_title_cases_unknown_names() {
        assert_eq!(pretty_plan("custom"), "Custom");
        assert_eq!(pretty_plan(""), "");
    }

    #[test]
    fn fmt_num_keeps_large_values_short() {
        assert_eq!(fmt_num(999), "999");
        assert_eq!(fmt_num(1_500), "1k");
        assert_eq!(fmt_num(1_000_000), "1M");
        assert_eq!(fmt_num(2_999_999), "2M");
    }

    #[test]
    fn account_identifier_prefers_email() {
        let account = account_with_identity(Some("person@example.com"), Some("acct-123"));

        assert_eq!(account_identifier(&account), "person@example.com");
    }

    #[test]
    fn account_identifier_falls_back_to_short_account_id() {
        let account = account_with_identity(
            None,
            Some("account-identifier-that-is-long-enough-to-shorten"),
        );

        assert_eq!(account_identifier(&account), "account-iden…-shorten");
    }

    #[test]
    fn account_identifier_falls_back_to_short_config_id() {
        let account = account_with_identity(None, None);

        assert_eq!(account_identifier(&account), "oai-fallback…34567890");
    }

    #[test]
    fn ordered_windows_prioritizes_primary_and_weekly_limits() {
        let mut windows = HashMap::new();
        windows.insert(
            "tokens".to_string(),
            LimitWindow {
                remaining: Some(1),
                limit: Some(2),
                resets_at: None,
            },
        );
        windows.insert(
            "weekly".to_string(),
            LimitWindow {
                remaining: Some(3),
                limit: Some(4),
                resets_at: None,
            },
        );
        windows.insert(
            "messages".to_string(),
            LimitWindow {
                remaining: Some(5),
                limit: Some(6),
                resets_at: None,
            },
        );

        let snapshot = QuotaSnapshot {
            account_id: "id".to_string(),
            plan: None,
            subscription_expires_at: None,
            windows,
            fetched_at: chrono::Utc::now(),
            fetch_error: None,
        };

        let names: Vec<_> = ordered_windows(&snapshot)
            .into_iter()
            .map(|(name, _)| name)
            .collect();

        assert_eq!(names, vec!["messages", "weekly", "tokens"]);
    }

    #[test]
    fn window_labels_normalize_provider_specific_names() {
        assert_eq!(window_label("7d"), "weekly");
        assert_eq!(window_label("weekly"), "weekly");
        assert_eq!(window_label("credits EUR"), "credits");
        assert_eq!(window_label("messages"), "messages");
    }

    #[test]
    fn render_remaining_handles_known_and_unknown_limits() {
        assert_eq!(
            render_remaining(&LimitWindow {
                remaining: Some(42),
                limit: Some(100),
                resets_at: None,
            }),
            "42/100 left"
        );
        assert_eq!(
            render_remaining(&LimitWindow {
                remaining: Some(42),
                limit: None,
                resets_at: None,
            }),
            "42 left"
        );
    }

    #[test]
    fn render_subscription_expiry_describes_known_and_unknown_expiry() {
        let mut snapshot = QuotaSnapshot {
            account_id: "id".to_string(),
            plan: Some("plus".to_string()),
            subscription_expires_at: Some(chrono::Utc::now() + Duration::hours(2)),
            windows: HashMap::new(),
            fetched_at: chrono::Utc::now(),
            fetch_error: None,
        };

        assert!(render_subscription_expiry(&snapshot).contains("expires in"));

        snapshot.subscription_expires_at = None;
        assert!(render_subscription_expiry(&snapshot).contains("expiry unknown"));

        snapshot.plan = Some("free".to_string());
        assert!(render_subscription_expiry(&snapshot).contains("no subscription"));
    }
}
