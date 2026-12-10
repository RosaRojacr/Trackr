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
    /// An enrolled pair can add private_omp_sha256 and private_launch:{broker_socket,model}
    /// together to pin both private executables and configure the private receiver's launch broker.
    /// A single native_editor may add native_launch:{broker_socket,model,herdr_sha256}
    /// for bare omp in the ordinary unnamed Herdr session. For a private named receiver set
    /// herdr_session and add client:"installation" and omp_sha256 to native_launch. Neither
    /// profile migrates a session or replaces the login's ordinary Herdr or OMP.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Skip desktop operations. Only an installation-owned named receiver may be started headlessly.
    #[arg(long, global = true)]
    backend_only: bool,
    /// Require already-running coexistence peers with these exact boot:pid:start identities. Never start a receiver.
    #[arg(long, num_args = 2, value_names = ["LEGACY", "PRIVATE_EDITOR"])]
    require_source_incarnations: Option<Vec<String>>,
    /// Guarded cold coexistence launch (first enrollment or staged transition): require this exact legacy boot:pid:start and a vacant private slot.
    #[arg(long, value_name = "LEGACY", requires = "enrollment_source_witness", conflicts_with = "require_source_incarnations")]
    enroll_source_incarnation: Option<String>,
    /// New private file for the authenticated source pair; persisted before any enrolled backend can start.
    #[arg(long, value_name = "PATH", requires = "enroll_source_incarnation")]
    enrollment_source_witness: Option<PathBuf>,
    /// Cold rollback only: source legacy history evidence from this exact installation's sealed runtime selection.
    #[arg(long, value_name = "PATH", requires = "enroll_source_incarnation")]
    rollback_history_from_selection: Option<PathBuf>,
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
    /// Attach the real Herdr client to this installation's already-running, qualified named receiver.
    OpenHerdr,
    /// Read-only native_launch preflight: print the authenticated single receiver's exact source witness.
    CheckSource {
        /// Also verify the HTTP, launch broker and editor listeners and this backend's launch environment.
        #[arg(long)]
        backend_pid: Option<u32>,
    },
    /// Read-only staged-pair check. Requires existing enrollment, live legacy birth and exact private pins.
    CheckPairedRuntime {
        #[arg(long)]
        herdr_sha256: String,
        #[arg(long)]
        omp_sha256: String,
        #[arg(long)]
        legacy_incarnation: String,
        /// Reuse this exact live private birth. Omit only to require an empty private slot with no retained owners.
        #[arg(long)]
        private_incarnation: Option<String>,
        /// Check this prospective backend instead of the not-yet-updated configured backend. Never used by launch.
        #[arg(long)]
        candidate_backend: Option<PathBuf>,
    },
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
        Some(Command::OpenHerdr) => {
            let path = match arguments.config {
                Some(path) => path,
                None => install::default_config_path()?,
            }.canonicalize().context("Cannot resolve launcher configuration")?;
            launcher::open_herdr(&path).await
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
                SourceStart::EnrollVacant { legacy, witness,
                    rollback_history_from_selection: arguments.rollback_history_from_selection.as_deref() }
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
