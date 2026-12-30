use std::{
    env,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use clap::Parser;
use herdr_trackr::{
    api::{self, AppState},
    idle_inhibit,
    launcher::{DatabaseLock, prepare_save_directory},
    store,
};

#[derive(Debug, Parser)]
#[command(about = "Trackr HTTP service")]
struct Args {
    /// Print the supported installation source contract and exit without opening sockets or databases.
    #[arg(long, exclusive = true)]
    native_source_contract: bool,
    /// Print support for witnessed single-source native launch; no database or service is opened.
    #[arg(long, exclusive = true)]
    normal_native_contract: bool,
    /// Print support for the pinned, named installation client; no database or service is opened.
    #[arg(long, exclusive = true)]
    installation_client_contract: bool,
    /// Print support for pinned private runtime + broker on an already-enrolled pair; no database or socket I/O.
    #[arg(long, exclusive = true)]
    paired_runtime_contract: bool,
    /// Print the pre-write check for a queued launcher using obsolete source settings.
    #[arg(long, exclusive = true)]
    launcher_profile_fence_contract: bool,
    /// Print the signed external completion-check contract without opening sockets or databases.
    #[arg(long, exclusive = true)]
    completion_check_contract: bool,
    /// Absolute SQLite path (or TASK_TRACKER_DB); database and .lock must be private, user-owned, singly linked regular files (use 0600).
    #[arg(long)]
    database: Option<PathBuf>,
    /// Loopback-only, unauthenticated listener. Any local account may reach it; use only on trusted single-user hosts.
    #[arg(long, default_value = "127.0.0.1:8000")]
    listen: SocketAddr,
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// Project snapshot directory (default: the project working directory/saves).
    #[arg(long)]
    save_directory: Option<PathBuf>,
    /// Ordinary extension state. PATH.extension.json also checks its originating launcher config PATH before admitting writes.
    #[arg(long)]
    extension_state: Option<PathBuf>,
    /// Migrate and integrity-check an updater's private SQLite backup, then exit without starting services or recovering execution state. Never use on the live database.
    #[arg(long, conflicts_with = "recover_prelaunch_runtimes")]
    migrate_database_only: bool,
    /// Updater-only offline cleanup of confirmed prelaunch tabs. Requires this exact maintenance UUID and exclusive database ownership; starts no services or execution.
    #[arg(long, value_name = "MAINTENANCE_UUID")]
    recover_prelaunch_runtimes: Option<uuid::Uuid>,
    /// Offline post-reboot recovery only: under both database locks, re-attest an existing v2
    /// legacy workspace set against the live stock peer pinned by this paired launch config.
    /// Starts no workers/services, authorizes no terminal, and does not enroll the private peer.
    #[arg(long, value_name = "PAIRED_LAUNCH_JSON", requires = "database",
          conflicts_with_all = ["migrate_database_only", "recover_prelaunch_runtimes", "extension_state", "workdir", "save_directory"])]
    reattest_cold_legacy: Option<PathBuf>,
    /// Offline post-reboot recovery of a stopped named installation against its
    /// restored, launcher-owned Herdr layout. Leaves old owners paused, retains
    /// their session history, and starts no broker, agents or other services.
    #[arg(long, value_name = "LAUNCH_JSON", requires = "database",
          conflicts_with_all = ["reattest_cold_legacy", "migrate_database_only", "recover_prelaunch_runtimes", "extension_state", "workdir", "save_directory"])]
    reattest_cold_installation: Option<PathBuf>,
    /// Exact retired receiver for a planned same-boot rotation or witnessed crash recovery.
    #[arg(long, requires = "reattest_cold_installation", value_name = "BOOT:PID:START")]
    retired_receiver: Option<String>,
    /// Recover an idle, disconnected named installation after a receiver crash.
    /// Restore the saved layout only. Preserve Play generations with owners paused.
    #[arg(long, requires = "retired_receiver", value_name = "PRE_RESTART_SESSION_JSON")]
    recover_idle_crash: Option<PathBuf>,
}

fn migrate_database(database: &Path) -> anyhow::Result<()> {
    let _lock = DatabaseLock::acquire(database)?;
    store::initialize_checked(database)?;
    println!(
        "Database migration and integrity checks succeeded: {}",
        database.display()
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    herdr_trackr::handle_command_guard();
    serve()
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    herdr_trackr::set_process_name()?;
    let args = Args::parse();
    if args.native_source_contract {
        println!("trackr.native_sources/1");
        return Ok(());
    }
    if args.normal_native_contract {
        println!("trackr.normal_native/1");
        return Ok(());
    }
    if args.installation_client_contract {
        println!("trackr.installation_client/1");
        return Ok(());
    }
    if args.paired_runtime_contract {
        println!("trackr.paired_runtime/1");
        return Ok(());
    }
    if args.launcher_profile_fence_contract {
        println!("trackr.launcher_profile_fence/1");
        return Ok(());
    }
    if args.completion_check_contract {
        println!("trackr.completion_check/1");
        return Ok(());
    }
    if !args.migrate_database_only && !args.listen.ip().is_loopback() {
        bail!("Trackr may only listen on a loopback address");
    }
    let database = args
        .database
        .or_else(|| env::var_os("TASK_TRACKER_DB").map(PathBuf::from))
        .context("Set TASK_TRACKER_DB to an absolute SQLite file path")?;
    if !database.is_absolute() {
        bail!("TASK_TRACKER_DB must be an absolute SQLite file path");
    }
    let named_recovery = args.reattest_cold_installation.is_some();
    if let Some(path) = args.reattest_cold_installation.or(args.reattest_cold_legacy) {
        ensure!(path.is_absolute() && path.canonicalize()? == path && database.canonicalize()? == database
            && database.is_file(), "Cold recovery needs canonical existing configuration and database paths");
        let config = herdr_trackr::launcher::LaunchConfig::load(&path)?;
        ensure!(config.database == database && config.backend.canonicalize()? == env::current_exe()?,
            "Cold recovery must run the selected backend against its configured database");
        let _lock = DatabaseLock::acquire(&database)?;
        if named_recovery {
            let count = herdr_trackr::launcher::reattest_cold_installation(
                &path, &config, args.retired_receiver.as_deref(), args.recover_idle_crash.as_deref(),
            ).await?;
            println!("Re-attested {count} durable installation workspaces. Previous owners are paused; no backend or agent started.");
        } else {
            let count = herdr_trackr::launcher::reattest_cold_legacy(&path, &config).await?;
            println!("Re-attested {count} durable legacy workspaces. No agent, queue or private receiver started.");
        }
        return Ok(());
    }
    if args.migrate_database_only {
        return migrate_database(&database);
    }
    if let Some(owner) = args.recover_prelaunch_runtimes {
        ensure!(database.is_file(), "Recovery requires an existing database");
        let _lock = DatabaseLock::acquire(&database)?;
        store::check_recovery_source_policy(&database)?;
        ensure!(
            herdr_trackr::maintenance::get(&database)?.operation_id == Some(owner),
            "Offline runtime recovery requires the exact maintenance owner"
        );
        let workdir = args.workdir.context("Offline runtime recovery requires --workdir")?;
        ensure!(workdir.is_absolute(), "--workdir must be absolute");
        let executor = herdr_trackr::executor::VerifiedOmpExecutor::new(
            database, workdir, herdr_trackr::usage::UsageGuard::disabled(), String::new(),
        );
        executor.recover_prelaunch_runtimes().await.map_err(anyhow::Error::msg)?;
        println!("Confirmed prelaunch runtime cleanup completed; maintenance remains held.");
        return Ok(());
    }
    if args
        .extension_state
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        bail!("--extension-state must be an absolute path");
    }
    // Reserve the endpoint before creating files, migrating or recovering state.
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    if let Some(parent) = database.parent() {
        fs::create_dir_all(parent)?;
    }
    let database = if database.exists() {
        database.canonicalize()?
    } else {
        database
            .parent()
            .context("Database path must have a parent directory")?
            .canonicalize()?
            .join(
                database
                    .file_name()
                    .context("Database path must name a file")?,
            )
    };
    let _lock = DatabaseLock::acquire(&database)?;
    herdr_trackr::retain_command_database_lock(_lock.database_file())?;
    let workdir = args
        .workdir
        .or_else(|| env::var_os("TASK_TRACKER_WORKDIR").map(PathBuf::from))
        .unwrap_or(env::current_dir()?);
    let workdir = std::path::absolute(workdir)?;
    let save_directory = match args
        .save_directory
        .or_else(|| env::var_os("TASK_TRACKER_SAVE_DIRECTORY").map(PathBuf::from))
    {
        Some(path) => path,
        None => workdir.join("saves"),
    };
    herdr_trackr::launcher::check_launcher_profile(
        args.extension_state.as_deref(), &database, &workdir, &save_directory, args.listen,
    )?;
    prepare_save_directory(&save_directory)?;
    if let Err(error) = herdr_trackr::inspection::prepare_context_presets(&workdir) {
        eprintln!("Context presets unavailable: {error}");
    }
    store::initialize(&database)?;
    let address = listener.local_addr()?;
    let state = AppState::new(
        database,
        workdir,
        save_directory,
        format!("http://{address}"),
        args.extension_state,
    )?;
    println!("Trackr listening on http://{address}");
    let queue = state.queue.clone();
    let usage = state.usage.clone();
    let (release_inhibitors, inhibitor_stop) = tokio::sync::oneshot::channel();
    let inhibitors = tokio::spawn(idle_inhibit::run(
        queue.subscribe_playback(),
        inhibitor_stop,
    ));
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = async move {
        axum::serve(listener, api::router(state))
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    };
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => {
            let cleaned = queue.shutdown().await;
            usage.shutdown().await;
            cleaned.context("Could not safely stop owned task agents")
                .and_then(|()| result.context("HTTP service failed"))
        }
        _ = shutdown_signal() => {
            queue.begin_shutdown();
            let _ = shutdown.send(());
            let (served, cleaned) = tokio::join!(&mut server, queue.shutdown());
            usage.shutdown().await;
            cleaned.context("Could not safely stop owned task agents")
                .and_then(|()| served.context("HTTP service failed"))
        }
    };
    let _ = release_inhibitors.send(());
    inhibitors
        .await
        .context("Idle/sleep inhibitor monitor stopped unexpectedly")?;
    result
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = terminate.recv() => {},
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn database_and_lock_creation_are_private() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        let _owner = DatabaseLock::acquire(&database).unwrap();
        for path in [&database, &database.with_extension("sqlite3.lock")] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn database_hardlink_cannot_create_another_owner() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        fs::write(&database, b"preserved").unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
        let _owner = DatabaseLock::acquire(&database).unwrap();
        let alias = directory.path().join("alias.sqlite3");
        fs::hard_link(&database, &alias).unwrap();
        assert!(DatabaseLock::acquire(&alias).is_err());
        assert_eq!(fs::read(&database).unwrap(), b"preserved");
    }

    #[test]
    fn removing_sidecar_does_not_release_database_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        let owner = DatabaseLock::acquire(&database).unwrap();
        fs::remove_file(database.with_extension("sqlite3.lock")).unwrap();
        assert!(DatabaseLock::acquire(&database).is_err());
        drop(owner);
        let _next_owner = DatabaseLock::acquire(&database).unwrap();
    }

    #[test]
    fn database_lock_does_not_follow_sidecar_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        let target = directory.path().join("unrelated");
        fs::write(&target, b"preserved").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, database.with_extension("sqlite3.lock")).unwrap();
        assert!(DatabaseLock::acquire(&database).is_err());
        assert_eq!(fs::read(target).unwrap(), b"preserved");
    }

    #[test]
    fn database_lock_rejects_fifo_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        let path = std::ffi::CString::new(
            database
                .with_extension("sqlite3.lock")
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(DatabaseLock::acquire(&database).is_err());
    }

    #[test]
    fn existing_non_private_database_and_sidecar_are_not_adopted() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        fs::write(&database, b"preserved").unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(DatabaseLock::acquire(&database).is_err());
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
        let sidecar = database.with_extension("sqlite3.lock");
        fs::write(&sidecar, b"preserved lock").unwrap();
        fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(DatabaseLock::acquire(&database).is_err());
        assert_eq!(fs::read(database).unwrap(), b"preserved");
        assert_eq!(fs::read(sidecar).unwrap(), b"preserved lock");
    }

    #[test]
    fn offline_integrity_failure_preserves_preexisting_schema_and_version() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        let db = rusqlite::Connection::open(&database).unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch("CREATE TABLE sentinel(a INTEGER CHECK(a=1));
            PRAGMA ignore_check_constraints=ON;
            INSERT INTO sentinel VALUES(42);
            PRAGMA ignore_check_constraints=OFF;").unwrap();
        let check = || db.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [], |row| row.get::<_, i64>(0)).unwrap();
        let error = migrate_database(&database).unwrap_err().to_string();
        assert!(error.contains("CHECK constraint failed in sentinel"), "{error}");
        assert!(error.contains("no migration committed"), "{error}");
        assert_eq!(check(), 1);
        assert_eq!(db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(db.query_row("SELECT a FROM sentinel", [], |row| row.get::<_, i64>(0)).unwrap(), 42);
        db.execute("UPDATE sentinel SET a=1", []).unwrap();
        migrate_database(&database).unwrap();
        assert!(check() > 1);
        assert_eq!(db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), 2);
    }
}
