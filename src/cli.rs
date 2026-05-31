use clap::{Parser, Subcommand, ValueEnum};

use crate::config::Provider;

#[derive(Parser)]
#[command(
    name = "quotactl",
    about = "Track AI quota across multiple accounts",
    long_about = None,
    version,
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Force-fetch fresh quota data from all providers
    Refresh,

    /// Add a new account via OAuth
    Add {
        /// Provider to authenticate with
        provider: AddProvider,

        /// Short label for this account (e.g. "work", "personal")
        #[arg(short, long)]
        label: Option<String>,
    },

    /// Remove an account by label or ID
    Remove {
        /// Account label or ID
        account: String,
    },

    /// List configured accounts
    List,

    /// Install the current executable to the system PATH (requires sudo)
    Install,

    /// Remove the installed executable from the system PATH (requires sudo)
    Uninstall,
}

#[derive(ValueEnum, Clone, Debug)]
pub enum AddProvider {
    Anthropic,
    Openai,
}

impl From<AddProvider> for Provider {
    fn from(provider: AddProvider) -> Self {
        match provider {
            AddProvider::Anthropic => Provider::Anthropic,
            AddProvider::Openai => Provider::OpenAI,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_provider_converts_to_config_provider() {
        assert_eq!(Provider::from(AddProvider::Anthropic), Provider::Anthropic);
        assert_eq!(Provider::from(AddProvider::Openai), Provider::OpenAI);
    }
}
