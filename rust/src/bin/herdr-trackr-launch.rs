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
    after_help = "Manage the OMP extension with herdr-trackr-launch [--config PATH] extension enable|disable|status. Use the same --config path as the installed extension. You don't need --agent-dir, a backend connection or changes to OMP settings.\n\nThe setting is saved beside the launch configuration in PATH.extension.json (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json.extension.json or $HOME/.config/herdr-trackr/launch.json.extension.json). If the file is missing, the extension stays enabled for compatibility.\n\nRestart OMP to apply changes. This won't unload existing hooks or replay committed managed tasks. The extension controls observation and integration. Composer prompts always run natively."
)]
struct Arguments {
    /// Launch configuration (default: $XDG_CONFIG_HOME/herdr-trackr/launch.json).
    /// To pin one editor, set native_editor to {herdr,omp,herdr_socket,owner_socket} using absolute paths.
    /// For two sources, use source_coexistence instead: {legacy:{herdr,herdr_socket,sha256},
    /// private_session,private_herdr_sha256,native_editor:{herdr,omp,herdr_socket,owner_socket}}.
    /// For an enrolled pair, add both private_omp_sha256 and private_launch:{broker_socket,model}
    /// to pin both private executables and configure the private receiver's launch broker.
    /// With one native_editor, add native_launch:{broker_socket,model,herdr_sha256} to run bare
    /// omp in the default unnamed Herdr session. For a private named receiver, set herdr_session
    /// and add client:"installation" and omp_sha256 to native_launch. Neither profile migrates
    /// sessions or replaces your usual Herdr or OMP installation.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Skip desktop actions. Only a named receiver owned by this installation can start without a desktop.
    #[arg(long, global = true)]
    backend_only: bool,
    /// Require both sources to be running with these exact boot:pid:start IDs. Never start a receiver.
    #[arg(long, num_args = 2, value_names = ["LEGACY", "PRIVATE_EDITOR"])]
    require_source_incarnations: Option<Vec<String>>,
    /// Start a private receiver for first enrollment or a staged transition. The legacy receiver must match this boot:pid:start ID and the private slot must be empty.
    #[arg(long, value_name = "LEGACY", requires = "enrollment_source_witness", conflicts_with = "require_source_incarnations")]
    enroll_source_incarnation: Option<String>,
    /// Save the authenticated source pair to a new private file before starting any enrolled backend.
    #[arg(long, value_name = "PATH", requires = "enroll_source_incarnation")]
    enrollment_source_witness: Option<PathBuf>,
    /// Cold rollback only: read legacy history evidence from this installation's sealed runtime selection.
    #[arg(long, value_name = "PATH", requires = "enroll_source_incarnation")]
    rollback_history_from_selection: Option<PathBuf>,
    /// Managed rollback only: launch without a profile and require the original legacy boot:pid:start ID. Never start Herdr.
    #[arg(long, value_name = "LEGACY", conflicts_with_all = ["enroll_source_incarnation", "require_source_incarnations"])]
    require_legacy_incarnation: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Install the binaries built alongside this launcher and the /trackr command for the current user.
    Install(InstallOptions),
    /// Validate the launch configuration and executable pins without contacting or starting any service.
    CheckConfig,
    /// Open the native Herdr client on this installation's verified named receiver.
    OpenHerdr {
        /// If stopped, restore only the saved terminal layout. Never start Trackr or resume agents.
        #[arg(long)]
        restore_layout: bool,
    },
    /// Open this installation's dashboard on one live Herdr pane's workspace.
    OpenWorkspace {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        pane: String,
    },
    /// Verify the single receiver configured by native_launch and print its authenticated source record. Read-only.
    CheckSource {
        /// Also verify the HTTP, launch broker and editor listeners and this backend's launch environment.
        #[arg(long)]
        backend_pid: Option<u32>,
    },
    /// Check a staged pair without changing it. Requires prior enrollment, the original running legacy receiver and matching private executable hashes.
    CheckPairedRuntime {
        #[arg(long)]
        herdr_sha256: String,
        #[arg(long)]
        omp_sha256: String,
        #[arg(long)]
        legacy_incarnation: String,
        /// Require this running private receiver's exact boot:pid:start ID. Omit only to require an empty private slot with no retained owners.
        #[arg(long)]
        private_incarnation: Option<String>,
        /// Check this candidate backend instead of the configured one. This does not change which backend starts.
        #[arg(long)]
        candidate_backend: Option<PathBuf>,
    },
    /// Manage the Trackr extension for the next OMP launch.
    #[command(
        after_help = "This command uses PATH.extension.json next to --config PATH and does not load the backend. If the file is missing, the extension stays enabled for compatibility. Restart OMP after enabling or disabling it. The setting does not affect existing managed task bridges or replay submitted prompts."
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
        Some(Command::OpenHerdr { restore_layout }) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            }.canonicalize().context("Cannot resolve launcher configuration")?;
            launcher::open_herdr(&path, restore_layout).await
        }
        Some(Command::OpenWorkspace { socket, workspace, pane }) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            };
            launcher::open_workspace(&path, &socket, &workspace, &pane).await
        }
        Some(Command::CheckSource { backend_pid }) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            }.canonicalize().context("Cannot resolve launcher configuration")?;
            println!("{}", launcher::check_source(&path, backend_pid).await?);
            Ok(())
        }
        Some(Command::CheckPairedRuntime { herdr_sha256, omp_sha256, legacy_incarnation, private_incarnation, candidate_backend }) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            };
            println!("{}", launcher::check_paired_runtime(&path, &herdr_sha256, &omp_sha256,
                &legacy_incarnation, private_incarnation.as_deref(), candidate_backend.as_deref()).await?);
            Ok(())
        }
        action @ (Some(Command::CheckConfig) | None) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            };
            let path = fs::canonicalize(&path).with_context(|| format!(
                "Cannot open Trackr configuration {}. Run herdr-trackr-launch install first or use --config to select an existing file", path.display()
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
                SourceStart::EnrollVacant { legacy, witness,
                    rollback_history_from_selection: arguments.rollback_history_from_selection.as_deref() }
            } else if let Some(ids) = &arguments.require_source_incarnations {
                SourceStart::Existing { legacy: &ids[0], private: &ids[1] }
            } else if let Some(legacy) = &arguments.require_legacy_incarnation {
                SourceStart::LegacyRollback { legacy }
            } else {
                SourceStart::Normal
            };
            if mode == LaunchMode::Desktop && matches!(sources, SourceStart::Normal) {
                return launcher::launch_desktop(&path).await;
            }
            launcher::launch(&path, mode, sources).await
        }
    }
}
