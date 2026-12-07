use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use herdr_trackr::{
    install::{self, ExtensionCommand, InstallOptions},
    launcher::{self, LaunchConfig, LaunchMode, SourceStart},
};

#[derive(Parser)]
#[command(
    name = "herdr-trackr-launch",
    about = "Install, manage or open native Trackr",
    after_help = "Extension management: herdr-trackr-launch [--config PATH] extension enable|disable|status. State is stored at PATH.extension.json, adjacent to the launch configuration (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json.extension.json, or $HOME/.config/herdr-trackr/launch.json.extension.json). The installed extension uses its embedded configuration path; select that same --config for management. No --agent-dir, backend connection or OMP settings change is needed. Missing state means legacy enabled. Changes apply only after restarting OMP; existing hooks and committed managed tasks are not unloaded or replayed. Composer prompts always execute natively; extension selection controls observation and integration."
)]
struct Arguments {
    /// Launch configuration (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json).
    /// Optional native_editor in that JSON pins {herdr,omp,herdr_socket,owner_socket}
    /// (absolute paths). Alternatively source_coexistence pins {legacy:{herdr,herdr_socket,sha256},
    /// private_session,private_herdr_sha256,native_editor:{herdr,omp,herdr_socket,owner_socket}}.
    /// Omit both for ordinary launch. Neither mode migrates existing sessions.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Skip desktop operations. Existing Herdr is required; coexistence may start only its private named server.
    #[arg(long, global = true)]
    backend_only: bool,
    /// Require already-running coexistence peers with these exact boot:pid:start identities. Never start a receiver.
    #[arg(long, num_args = 2, value_names = ["LEGACY", "PRIVATE_EDITOR"])]
    require_source_incarnations: Option<Vec<String>>,
    /// First coexistence enrollment: require this exact legacy boot:pid:start and start only a vacant private slot.
    #[arg(long, value_name = "LEGACY", requires = "enrollment_source_witness", conflicts_with = "require_source_incarnations")]
    enroll_source_incarnation: Option<String>,
    /// New private file for the authenticated source pair; persisted before any enrolled backend can start.
    #[arg(long, value_name = "PATH", requires = "enroll_source_incarnation")]
    enrollment_source_witness: Option<PathBuf>,
    /// Managed rollback only: require this original legacy boot:pid:start on an unprofiled launch. Never start Herdr.
    #[arg(long, value_name = "LEGACY", conflicts_with_all = ["enroll_source_incarnation", "require_source_incarnations"])]
    require_legacy_incarnation: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Install built sibling binaries and the user-local OMP /trackr command.
    Install(InstallOptions),
    /// Validate the launch configuration and executable pins without contacting or starting any service.
    CheckConfig,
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
        (!arguments.backend_only && arguments.require_source_incarnations.is_none()
            && arguments.require_legacy_incarnation.is_none()
            && arguments.enroll_source_incarnation.is_none()) || arguments.command.is_none(),
        "Launch flags cannot be combined with a subcommand"
    );
    match arguments.command {
        Some(Command::Install(mut options)) => {
            options.config = arguments.config;
            install::run(options)
        }
        Some(Command::Extension { command }) => {
            install::run_extension(arguments.config.as_deref(), command)
        }
        action @ (Some(Command::CheckConfig) | None) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            };
            let path = fs::canonicalize(&path).with_context(|| format!(
                "Cannot open Trackr configuration {}; run herdr-trackr-launch install first or select an existing --config", path.display()
            ))?;
            let mode = if arguments.backend_only {
                LaunchMode::BackendOnly
            } else {
                LaunchMode::Desktop
            };
            if action.is_some() {
                let config = LaunchConfig::load(&path)
                    .with_context(|| format!("Invalid Trackr configuration {}", path.display()))?;
                return launcher::validate_config(&path, &config, mode).await;
            }
            let sources = if let (Some(legacy), Some(witness)) = (&arguments.enroll_source_incarnation, &arguments.enrollment_source_witness) {
                SourceStart::EnrollVacant { legacy, witness }
            } else if let Some(ids) = &arguments.require_source_incarnations {
                SourceStart::Existing { legacy: &ids[0], private: &ids[1] }
            } else if let Some(legacy) = &arguments.require_legacy_incarnation {
                SourceStart::LegacyRollback { legacy }
            } else {
                SourceStart::Normal
            };
            launcher::launch(&path, mode, sources).await
        }
    }
}
