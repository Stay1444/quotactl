mod auth;
mod cache;
mod cli;
mod config;
mod display;
mod providers;

use anyhow::{Context, Result, bail};
use chrono::Duration;
use clap::Parser;
use cli::{AddProvider, Cli, Command};
use config::{Account, Config, Credentials, Provider};
use owo_colors::OwoColorize;
use providers::UsageProvider;
use std::path::{Path, PathBuf};

const STALE_THRESHOLD_MINS: i64 = 30;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("\n  {} {}\n", "error:".red().bold(), e);
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        None => cmd_status().await,
        Some(Command::Refresh) => cmd_refresh().await,
        Some(Command::Add { provider, label }) => cmd_add(provider, label).await,
        Some(Command::Remove { account }) => cmd_remove(&account).await,
        Some(Command::List) => cmd_list().await,
        Some(Command::Install) => cmd_install(),
        Some(Command::Uninstall) => cmd_uninstall(),
    }
}

async fn cmd_status() -> Result<()> {
    let mut config = Config::load()?;
    if config.accounts.is_empty() {
        println!();
        println!("  No accounts configured. Run:");
        println!("    quotactl add anthropic   to add a Claude account");
        println!("    quotactl add openai       to add a ChatGPT account");
        println!();
        return Ok(());
    }

    let mut cache = cache::QuotaCache::load().unwrap_or_default();
    let threshold = Duration::minutes(STALE_THRESHOLD_MINS);

    let stale: Vec<&Account> = config
        .accounts
        .iter()
        .filter(|a| {
            cache
                .get(&a.id)
                .map(|s| s.needs_refresh(threshold))
                .unwrap_or(true)
        })
        .collect();

    if !stale.is_empty() {
        eprint!(
            "  Refreshing {} account{}...",
            stale.len(),
            if stale.len() == 1 { "" } else { "s" }
        );

        let mut sub_config = config.clone();
        sub_config
            .accounts
            .retain(|a| stale.iter().any(|s| s.id == a.id));
        let fresh = providers::refresh_all(&mut sub_config).await?;

        for updated in &sub_config.accounts {
            if let Some(orig) = config.find_mut(&updated.id) {
                orig.credentials = updated.credentials.clone();
            }
        }
        config.save().ok();

        for (id, snap) in fresh.snapshots {
            cache.snapshots.insert(id, snap);
        }
        cache.save()?;
        eprintln!(" done.");
    }

    let oldest_age = config
        .accounts
        .iter()
        .filter_map(|a| cache.get(&a.id).map(|s| s.age()))
        .max();

    let pairs: Vec<(Account, Option<&cache::QuotaSnapshot>)> = config
        .accounts
        .iter()
        .map(|a| (a.clone(), cache.get(&a.id)))
        .collect();

    display::print_dashboard(&pairs, oldest_age);
    Ok(())
}

async fn cmd_refresh() -> Result<()> {
    let mut config = Config::load()?;
    if config.accounts.is_empty() {
        println!("No accounts configured.");
        return Ok(());
    }

    eprint!(
        "  Refreshing {} account{}...",
        config.accounts.len(),
        if config.accounts.len() == 1 { "" } else { "s" }
    );

    let cache = providers::refresh_all(&mut config).await?;
    eprintln!(" done.");

    let pairs: Vec<(Account, Option<&cache::QuotaSnapshot>)> = config
        .accounts
        .iter()
        .map(|a| (a.clone(), cache.get(&a.id)))
        .collect();

    display::print_dashboard(&pairs, Some(Duration::zero()));
    Ok(())
}

async fn cmd_add(provider: AddProvider, label: Option<String>) -> Result<()> {
    let mut config = Config::load()?;

    let provider = Provider::from(provider);
    let creds = provider
        .login()
        .await
        .with_context(|| format!("{} login", provider.display_name()))?;

    let label = label.unwrap_or_else(|| suggest_label(&config, &provider));
    let id = make_account_id(&provider, &creds);

    config.add_account(Account {
        id,
        provider,
        label: label.clone(),
        credentials: creds,
    });
    config.save()?;

    println!();
    println!("  Account '{}' added.", label.bold());
    println!("  Run {} to view quota.", "quotactl".bold());
    println!();
    Ok(())
}

fn suggest_label(config: &Config, provider: &Provider) -> String {
    let prefix = provider.default_label_prefix();
    let existing = config
        .accounts
        .iter()
        .filter(|a| &a.provider == provider)
        .count();
    if existing == 0 {
        prefix.to_string()
    } else {
        format!("{}-{}", prefix, existing + 1)
    }
}

fn make_account_id(provider: &Provider, creds: &Credentials) -> String {
    let prefix = provider.account_id_prefix();
    if let Some(email) = &creds.email {
        format!("{}-{}", prefix, email)
    } else if let Some(sub) = &creds.account_id {
        format!("{}-{}", prefix, &sub[..sub.len().min(16)])
    } else {
        format!("{}-{}", prefix, random_id())
    }
}

fn random_id() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
        u16::from_be_bytes(bytes[6..8].try_into().unwrap()),
        u16::from_be_bytes(bytes[8..10].try_into().unwrap()),
        {
            let mut n = 0u64;
            for b in &bytes[10..16] {
                n = n << 8 | *b as u64;
            }
            n
        }
    )
}

async fn cmd_remove(query: &str) -> Result<()> {
    let mut config = Config::load()?;

    match config.remove_by_label_or_id(query) {
        Some(removed) => {
            config.save()?;
            let mut cache = cache::QuotaCache::load().unwrap_or_default();
            cache.remove(&removed.id);
            cache.save()?;
            println!("  Removed account '{}'.", removed.label.bold());
        }
        None => bail!("no account found matching '{}'", query),
    }
    Ok(())
}

async fn cmd_list() -> Result<()> {
    let config = Config::load()?;
    display::print_list(&config.accounts);
    Ok(())
}

fn cmd_install() -> Result<()> {
    require_root("install")?;

    let source = std::env::current_exe().context("locating current executable")?;
    let target = install_path()?;

    if same_file(&source, &target) {
        println!("  quotactl is already installed at {}.", target.display());
        return Ok(());
    }

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating install directory {}", parent.display()))?;
    }

    std::fs::copy(&source, &target)
        .with_context(|| format!("copying {} to {}", source.display(), target.display()))?;
    set_executable_permissions(&target)?;

    println!("  Installed quotactl to {}.", target.display());
    Ok(())
}

fn cmd_uninstall() -> Result<()> {
    require_root("uninstall")?;

    let target = install_path()?;
    if !target.exists() {
        println!("  quotactl is not installed at {}.", target.display());
        return Ok(());
    }
    if !target.is_file() {
        bail!(
            "refusing to remove non-file install target {}",
            target.display()
        );
    }

    std::fs::remove_file(&target)
        .with_context(|| format!("removing installed executable {}", target.display()))?;

    println!("  Removed {}.", target.display());
    Ok(())
}

#[cfg(unix)]
fn install_path() -> Result<PathBuf> {
    Ok(PathBuf::from("/usr/local/bin/quotactl"))
}

#[cfg(not(unix))]
fn install_path() -> Result<PathBuf> {
    bail!("install/uninstall is currently only supported on Unix-like systems")
}

#[cfg(unix)]
fn require_root(command: &str) -> Result<()> {
    let output = std::process::Command::new("id")
        .arg("-u")
        .output()
        .context("checking effective user id")?;
    let uid = String::from_utf8_lossy(&output.stdout);
    if uid.trim() == "0" {
        Ok(())
    } else {
        bail!("{} requires sudo; run `sudo quotactl {}`", command, command)
    }
}

#[cfg(not(unix))]
fn require_root(command: &str) -> Result<()> {
    let _ = command;
    bail!("install/uninstall is currently only supported on Unix-like systems")
}

fn same_file(a: &Path, b: &Path) -> bool {
    let Ok(a) = a.canonicalize() else {
        return false;
    };
    let Ok(b) = b.canonicalize() else {
        return false;
    };
    a == b
}

#[cfg(unix)]
fn set_executable_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting executable permissions on {}", path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(email: Option<&str>, account_id: Option<&str>) -> Credentials {
        Credentials {
            access_token: "token".to_string(),
            refresh_token: None,
            expires_at: None,
            email: email.map(str::to_string),
            account_id: account_id.map(str::to_string),
        }
    }

    #[test]
    fn suggest_label_uses_provider_prefix_and_count() {
        let mut config = Config::default();

        assert_eq!(suggest_label(&config, &Provider::Anthropic), "claude");

        config.add_account(Account {
            id: "ant-1".to_string(),
            provider: Provider::Anthropic,
            label: "claude".to_string(),
            credentials: creds(None, None),
        });

        assert_eq!(suggest_label(&config, &Provider::Anthropic), "claude-2");
        assert_eq!(suggest_label(&config, &Provider::OpenAI), "chatgpt");
    }

    #[test]
    fn account_id_prefers_email_then_account_id_prefix() {
        assert_eq!(
            make_account_id(
                &Provider::OpenAI,
                &creds(Some("person@example.com"), Some("acct"))
            ),
            "oai-person@example.com"
        );
        assert_eq!(
            make_account_id(
                &Provider::Anthropic,
                &creds(None, Some("1234567890abcdefXYZ"))
            ),
            "ant-1234567890abcdef"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_path_targets_usr_local_bin() {
        assert_eq!(
            install_path().unwrap(),
            PathBuf::from("/usr/local/bin/quotactl")
        );
    }

    #[test]
    fn same_file_returns_false_for_missing_paths() {
        assert!(!same_file(
            Path::new("/definitely/missing/a"),
            Path::new("/definitely/missing/b")
        ));
    }
}
