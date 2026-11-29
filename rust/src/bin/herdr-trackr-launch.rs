use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use herdr_trackr::{
    install::{self, ExtensionCommand, InstallOptions},
    launcher::{self, LaunchConfig, LaunchMode},
};

#[derive(Parser)]
#[command(
    name = "herdr-trackr-launch",
    about = "Install, manage or open native Trackr",
    after_help = "Extension management: herdr-trackr-launch [--config PATH] extension enable|disable|status. State is stored at PATH.extension.json, adjacent to the launch configuration (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json.extension.json, or $HOME/.config/herdr-trackr/launch.json.extension.json). The installed extension uses its embedded configuration path; select that same --config for management. No --agent-dir, backend connection or OMP settings change is needed. Missing state means legacy enabled. Changes apply only after restarting OMP; existing hooks and committed managed tasks are not unloaded or replayed. Composer prompts always execute natively; extension selection controls observation and integration."
)]
struct Arguments {
    /// Launch configuration (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Start or reuse only the backend, without desktop operations; the selected Herdr session must already be running.
    #[arg(long, global = true)]
    backend_only: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Install built sibling binaries and the user-local OMP /trackr command.
    Install(InstallOptions),
    /// Select ordinary extension behavior for the next OMP launch.
    #[command(
        after_help = "Uses --config PATH plus .extension.json, without loading the backend. Missing state means legacy enabled. Restart OMP after enable/disable. Existing managed task bridges remain independent; no submitted prompt is replayed."
    )]
    Extension {
        #[command(subcommand)]
        command: ExtensionCommand,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    anyhow::ensure!(
        !arguments.backend_only || arguments.command.is_none(),
        "--backend-only cannot be combined with install or extension subcommands"
    );
    match arguments.command {
        Some(Command::Install(mut options)) => {
            options.config = arguments.config;
            install::run(options)
        }
        Some(Command::Extension { command }) => {
            install::run_extension(arguments.config.as_deref(), command)
        }
        None => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            };
            let path = fs::canonicalize(&path).with_context(|| format!(
                "Cannot open Trackr configuration {}; run herdr-trackr-launch install first or select an existing --config", path.display()
            ))?;
            let config: LaunchConfig = serde_json::from_slice(
                &fs::read(&path).with_context(|| format!("Read {}", path.display()))?,
            )
            .with_context(|| format!("Invalid Trackr configuration {}", path.display()))?;
            let mode = if arguments.backend_only {
                LaunchMode::BackendOnly
            } else {
                LaunchMode::Desktop
            };
            launcher::launch(&path, &config, mode).await
        }
    }
}
