use clap::{Parser, Subcommand};
use krometrail_core::SHARED_AGENT_PROFILE_NAME;

/// Local browser capture and agent-control runtime.
#[derive(Debug, Parser)]
#[command(name = "krometrail", version, about = "Rust browser capture runtime")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Check the runtime's browser integration availability and installation version.
    Doctor,
    /// Serve browser-control tools over MCP standard input and output.
    Mcp,
    /// Manage reusable browser profiles shared across agent harnesses.
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ProfileCommand {
    /// Open a named reusable profile in a visible browser window for manual sign-in.
    Open {
        /// Reusable profile name shared across agent harnesses.
        #[arg(default_value = SHARED_AGENT_PROFILE_NAME)]
        name: String,
        /// Optional initial URL to open in the sign-in window.
        url: Option<String>,
        /// Disable arbitrary page JavaScript evaluation (evaluate_page and JS wait conditions)
        /// whenever agents open this profile. Enabled by default when creating "agents".
        #[arg(long, conflicts_with = "allow_evaluate")]
        protect_session: bool,
        /// Allow evaluate_page and JS wait conditions when agents open this profile.
        #[arg(long, conflicts_with = "protect_session")]
        allow_evaluate: bool,
    },
    /// Enable or disable session protection on a named reusable profile without opening Chrome.
    Protect {
        /// Reusable profile name to update.
        #[arg(default_value = SHARED_AGENT_PROFILE_NAME)]
        name: String,
        /// Disable session protection so evaluate_page is allowed on this profile.
        #[arg(long)]
        off: bool,
    },
    /// List reusable managed profiles and whether each is currently in use.
    List,
}
