use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs, io,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStderr, ChildStdout, Command},
    time::{Instant, sleep},
};
#[cfg(test)]
use tokio::process::ChildStdin;

mod command_guard;
#[cfg(not(test))]
pub(crate) use command_guard::GuardedChild;
pub use command_guard::{handle_command_guard, retain_command_database_lock};

/// Give Trackr executables one Linux task-manager label without changing their
/// executable paths, command-line arguments, PIDs, or service ownership.
///
/// Call from the main thread at startup. This sets the process leader's `comm`;
/// worker thread names and separately executed third-party programs stay intact.
pub fn set_process_name() -> anyhow::Result<()> {
    use anyhow::Context;

    fs::write("/proc/self/comm", b"herdr-trackr")
        .context("Set Linux task-manager process name to herdr-trackr")
}

/// Linux start time is part of every process identity, including descendants.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProcessIdentity {
    pub pid: u32,
    start: String,
}

impl ProcessIdentity {
    // /proc/<pid>/stat fields 20 and 22. Read both in one record so a
    // reused PID cannot contribute a thread count for a different process.
    fn threads_and_start(stat: &str) -> Option<(&str, &str)> {
        let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
        if matches!(fields.next()?, "Z" | "X") { return None; }
        Some((fields.nth(16)?, fields.nth(1)?))
    }

    pub fn read(pid: u32) -> Option<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, start) = Self::threads_and_start(&stat)?;
        Some(Self { pid, start: start.to_owned() })
    }

    pub(crate) fn thread_count(&self) -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.pid)).ok()?;
        let (threads, start) = Self::threads_and_start(&stat)?;
        if start != self.start { return None; }
        threads.parse().ok()
    }

    pub(crate) fn incarnation(&self) -> Option<String> {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(format!("{}:{}:{}", boot.trim(), self.pid, self.start))
    }

    pub(crate) fn start_ticks(&self) -> Option<u64> {
        self.start.parse().ok()
    }

    pub fn alive(&self) -> bool {
        Self::read(self.pid).as_ref() == Some(self)
    }

    /// An unreadable /proc record is uncertainty, not proof of termination.
    pub fn confirmed_gone(&self) -> bool {
        if let Some(current) = Self::read(self.pid) {
            return current != *self;
        }
        match fs::read_to_string(format!("/proc/{}/stat", self.pid)) {
            Err(error) => error.kind() == io::ErrorKind::NotFound,
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().next())
                .is_some_and(|state| matches!(state, "Z" | "X")),
        }
    }

    fn signal(&self, signal: i32) {
        // Open a pidfd *before* rechecking start time: the handle cannot follow PID reuse.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, self.pid, 0) as i32 };
        if fd < 0 {
            return;
        }
        if self.alive() {
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd,
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
        unsafe {
            libc::close(fd);
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct OwnedProcesses(Arc<Mutex<BTreeMap<u32, ProcessIdentity>>>);

impl OwnedProcesses {
    /// Persist exact start times, never just PIDs, for retained runtime recovery.
    pub fn snapshot(&self) -> Vec<ProcessIdentity> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn from_snapshot(processes: Vec<ProcessIdentity>) -> Self {
        Self(Arc::new(Mutex::new(
            processes
                .into_iter()
                .map(|process| (process.pid, process))
                .collect(),
        )))
    }

    pub fn add_captured(&self, identity: ProcessIdentity) -> bool {
        let mut owned = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if owned.get(&identity.pid).is_some_and(|old| old != &identity) {
            return false;
        }
        owned.insert(identity.pid, identity);
        true
    }

    pub fn add_root(&self, pid: u32) -> Option<ProcessIdentity> {
        let identity = ProcessIdentity::read(pid)?;
        if !self.add_captured(identity.clone()) {
            return None;
        }
        self.collect();
        Some(identity)
    }

    pub fn collect(&self) {
        fn descend(
            identity: ProcessIdentity,
            owned: &mut BTreeMap<u32, ProcessIdentity>,
            visited: &mut std::collections::HashSet<u32>,
        ) {
            if !identity.alive() || !visited.insert(identity.pid) {
                return;
            }
            let Ok(threads) = fs::read_dir(format!("/proc/{}/task", identity.pid)) else {
                return;
            };
            for thread in threads.flatten() {
                let Ok(children) = fs::read_to_string(thread.path().join("children")) else {
                    continue;
                };
                for pid in children
                    .split_whitespace()
                    .filter_map(|s| s.parse::<u32>().ok())
                {
                    let Some(child) = ProcessIdentity::read(pid) else {
                        continue;
                    };
                    if owned.get(&pid).is_some_and(|old| old != &child) {
                        continue;
                    }
                    owned.insert(pid, child.clone());
                    descend(child, owned, visited);
                }
            }
        }
        let mut owned = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut visited = std::collections::HashSet::new();
        for identity in owned.values().cloned().collect::<Vec<_>>() {
            descend(identity, &mut owned, &mut visited);
        }
    }

    pub fn alive(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(ProcessIdentity::alive)
    }

    pub fn confirmed_gone(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .all(ProcessIdentity::confirmed_gone)
    }

    pub fn signal(&self, signal: i32) {
        self.collect();
        for process in self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .rev()
        {
            process.signal(signal);
        }
    }

    pub async fn wait_until(&self, deadline: Instant) -> bool {
        while self.alive() {
            self.collect();
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(50)).await;
        }
        true
    }

    pub async fn terminate(&self) -> Result<(), &'static str> {
        self.signal(libc::SIGTERM);
        if !self
            .wait_until(Instant::now() + Duration::from_secs(1))
            .await
        {
            self.signal(libc::SIGKILL);
            if !self
                .wait_until(Instant::now() + Duration::from_secs(5))
                .await
            {
                return Err(
                    "Owned task processes could not be stopped; cancellation is not complete.",
                );
            }
        }
        Ok(())
    }
}

/// A finite subprocess owns a fresh process group, not just sampled ancestry.
/// Keep its leader unreaped until the final group signal: that reserves the PID
/// even after exit, so group-ID reuse cannot authorize signalling a neighbor.
pub(crate) struct CommandChild {
    child: Child,
    group: Option<u32>,
    owned: OwnedProcesses,
}

impl CommandChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.process_group(0).kill_on_drop(true);
        let child = command.spawn()?;
        let group = child.id().expect("newly spawned child");
        let owned = OwnedProcesses::default();
        owned.add_root(group);
        Ok(Self {
            child,
            group: Some(group),
            owned,
        })
    }

    #[cfg(test)]
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    fn peek_exit(&self) -> io::Result<bool> {
        let pid = self
            .group
            .ok_or_else(|| io::Error::other("Command already reaped"))?;
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub fn exited(&self) -> io::Result<bool> {
        self.owned.collect();
        self.peek_exit()
    }

    fn signal_group(&self) -> io::Result<()> {
        // Also fail closed if some external reaper has taken our leader.
        self.peek_exit()?;
        let group = self.group.expect("unreaped command");
        if unsafe { libc::kill(-(group as libc::pid_t), libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    fn group_stopped(&self) -> io::Result<bool> {
        let group = self.group.expect("unreaped command");
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            let stat = match fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ESRCH) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let close = stat
                .iter()
                .rposition(|byte| *byte == b')')
                .ok_or_else(|| io::Error::other("Invalid process stat"))?;
            let fields = std::str::from_utf8(&stat[close + 1..])
                .map_err(|_| io::Error::other("Invalid process stat fields"))?;
            let mut fields = fields.split_whitespace();
            let state = fields.next();
            let _parent = fields.next();
            let process_group = fields.next().and_then(|value| value.parse::<u32>().ok());
            if process_group == Some(group) && !matches!(state, Some("Z" | "X")) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn stop_group(&self, deadline: Instant) -> io::Result<()> {
        while !self.group_stopped()? {
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "Command process group could not be stopped",
                ));
            }
            self.signal_group()?;
            sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    pub async fn finish(mut self) -> io::Result<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let signal = self.signal_group();
        let captured = self.owned.terminate().await;
        let stopped = if signal.is_ok() {
            self.stop_group(deadline).await
        } else {
            Ok(())
        };
        // No group operation may happen after wait releases the reserved PID.
        self.group = None;
        let status = tokio::time::timeout(Duration::from_secs(1), self.child.wait()).await;
        signal?;
        captured.map_err(io::Error::other)?;
        stopped?;
        if !self.owned.confirmed_gone() {
            return Err(io::Error::other(
                "Captured command descendants could not be confirmed stopped",
            ));
        }
        status.map_err(|_| io::Error::other("Command leader could not be reaped"))?
    }
}

impl Drop for CommandChild {
    fn drop(&mut self) {
        if self.group.is_some() {
            let _ = self.signal_group();
            self.owned.signal(libc::SIGKILL);
        }
    }
}

#[derive(Debug)]
pub(crate) enum CommandError {
    Missing,
    Io,
    Timeout,
    Rejected,
    Oversized,
}

/// The detached owner always waits/reaps, even when an HTTP request disappears.
pub(crate) async fn command(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    duration: Duration,
) -> Result<Vec<u8>, CommandError> {
    let program = program.to_owned();
    let args = args
        .iter()
        .map(|arg| OsString::from(*arg))
        .collect::<Vec<_>>();
    let cwd = cwd.map(Path::to_path_buf);
    tokio::spawn(async move {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = CommandChild::spawn(&mut command).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                CommandError::Missing
            } else {
                CommandError::Io
            }
        })?;
        let stdout = child.take_stdout().ok_or(CommandError::Io)?;
        let mut reader = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stdout
                .take(4 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| CommandError::Io)?;
            Ok::<_, CommandError>(bytes)
        });
        let deadline = Instant::now() + duration;
        let completed = loop {
            match child.exited() {
                Ok(true) => break Ok(()),
                Err(_) => break Err(CommandError::Io),
                Ok(false) => {}
            }
            if Instant::now() >= deadline {
                break Err(CommandError::Timeout);
            }
            sleep(Duration::from_millis(20)).await;
        };
        let cleanup = child.finish().await;
        if cleanup.is_err() {
            reader.abort();
            return Err(CommandError::Io);
        }
        let bytes = match tokio::time::timeout(Duration::from_secs(1), &mut reader).await {
            Ok(Ok(result)) => result?,
            _ => {
                reader.abort();
                let _ = reader.await;
                return Err(CommandError::Io);
            }
        };
        completed?;
        let status = cleanup.map_err(|_| CommandError::Io)?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(CommandError::Oversized);
        }
        if !status.success() {
            return Err(CommandError::Rejected);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| CommandError::Io)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_start_identity_is_never_owned() {
        let current = ProcessIdentity::read(std::process::id()).unwrap();
        let mut stale = current.clone();
        stale.start.push('0');
        assert!(!stale.alive());
        assert_eq!(stale.thread_count(), None);
        // A stale identity must not signal this test process.
        stale.signal(libc::SIGTERM);
        assert!(current.alive());
    }

    #[tokio::test]
    async fn finite_command_cleans_up_reparented_children_without_signalling_neighbors() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap().to_owned();
        let mut neighbor = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let running = tokio::spawn(async move {
            command(
                "sh",
                &[
                    "-c",
                    "echo \"$$\" > \"$1/ready\"; while [ ! -f \"$1/go\" ]; do sleep 0.01; done; sleep 60 </dev/null >/dev/null 2>&1 & echo \"$!\" > \"$1/child.pid\"; printf complete",
                    "finite-command",
                    &root,
                ],
                None,
                Duration::from_secs(5),
            )
            .await
        });
        let parent_pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = fs::read_to_string(directory.path().join("ready"))
                    && let Ok(pid) = pid.trim().parse::<u32>()
                {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        fs::write(directory.path().join("go"), "").unwrap();
        // Deliberately suspend this current-thread runtime while the shell forks
        // and exits. No ancestry sample can discover the reparented child.
        let exit_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while ProcessIdentity::read(parent_pid).is_some()
            && std::time::Instant::now() < exit_deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let parent_exited_between_samples = ProcessIdentity::read(parent_pid).is_none();
        let result = running.await.unwrap();
        let pid = fs::read_to_string(directory.path().join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let surviving_child = ProcessIdentity::read(pid);
        let neighbor_survived = neighbor.try_wait().unwrap().is_none();
        // Clean even the pre-fix failure before asserting the regression.
        if let Some(child) = &surviving_child {
            child.signal(libc::SIGKILL);
        }
        neighbor.kill().await.unwrap();
        assert_eq!(result.unwrap(), b"complete");
        assert!(
            parent_exited_between_samples,
            "fixture shell did not exit between samples"
        );
        assert!(
            neighbor_survived,
            "cleanup must not signal unrelated processes"
        );
        assert!(
            surviving_child.is_none(),
            "reparented command child survived cleanup"
        );
    }

    #[tokio::test]
    async fn finite_command_reaps_a_timed_out_child() {
        let result = command("sh", &["-c", "sleep 30"], None, Duration::from_millis(50)).await;
        assert!(matches!(result, Err(CommandError::Timeout)));
    }
}
