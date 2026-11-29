use std::{
    env,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{self, ExitStatus},
    sync::OnceLock,
    time::Duration,
};

#[cfg(not(test))]
use std::{io::Read, process::Stdio};
#[cfg(not(test))]
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

const ENTRY: &str = "--trackr-internal-command-guard";
// A duplicate of the backend's flock description, not a separately opened file.
static DATABASE_LOCK: OnceLock<File> = OnceLock::new();

#[doc(hidden)]
pub fn retain_workflow_database_lock(file: &File) -> io::Result<()> {
    DATABASE_LOCK
        .set(file.try_clone()?)
        .map_err(|_| io::Error::other("Workflow database lock already registered"))
}

#[cfg(not(test))]
pub(crate) struct WorkflowChild {
    child: Child,
    // EOF is the cancellation signal even when the backend is killed with SIGKILL.
    lifetime: UnixStream,
}

fn close_on_exec(fd: RawFd, set: bool) -> io::Result<()> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, if set { libc::FD_CLOEXEC } else { 0 }) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(test))]
impl WorkflowChild {
    pub(crate) fn spawn(program: String, args: Vec<String>, cwd: Option<String>) -> io::Result<Self> {
        let lock = DATABASE_LOCK
            .get()
            .ok_or_else(|| io::Error::other("No owned workflow database lock"))?
            .as_raw_fd();
        let (mut lifetime, guard) = UnixStream::pair()?;
        let guard_fd = guard.as_raw_fd();
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(ENTRY)
            .arg(guard_fd.to_string())
            .arg(lock.to_string())
            .arg(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        // The same lock must survive exec into the guard, but never into the command.
        // Both descriptors remain alive in this process through spawn(); fcntl in
        // the forked child changes only that child's descriptor flags.
        unsafe {
            command.pre_exec(move || {
                // A stopped process group that becomes orphaned receives
                // SIGHUP/SIGCONT when its owning backend dies. The guard must
                // already have its own session, independent of backend job control.
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                close_on_exec(guard_fd, false)?;
                close_on_exec(lock, false)
            });
        }
        let child = command.spawn()?;
        drop(guard);
        let mut response = [0; 4];
        lifetime.read_exact(&mut response)?;
        let errno = i32::from_ne_bytes(response);
        if errno != 0 {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(Self { child, lifetime })
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(crate) fn exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    pub(crate) async fn finish(self) -> io::Result<ExitStatus> {
        let Self { mut child, lifetime } = self;
        drop(lifetime);
        // Never kill the guard on timeout: descendants might still be live and
        // filesystem/database ownership must remain fenced until it can reap them.
        tokio::time::timeout(Duration::from_secs(6), child.wait())
            .await
            .map_err(|_| io::Error::other("Workflow guard could not confirm command cleanup"))?
    }
}

fn peer_closed(socket: &UnixStream, timeout_ms: i32) -> bool {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut poll, 1, timeout_ms) };
        if result >= 0 {
            // The parent never sends any bytes. Any subsequent input, EOF or
            // failure means the authorizing process is no longer supervising us.
            return result > 0;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return true;
        }
    }
}

fn reap_tree() {
    // This fresh, single-threaded process owns no other children. Reaping happens
    // only below, so a PID from our direct-child list cannot have been reused when
    // we signal it. As each parent exits its descendants (even setsid() children)
    // are adopted here. ECHILD, not a single /proc snapshot, proves the tree empty.
    loop {
        if let Ok(children) = fs::read_to_string("/proc/thread-self/children") {
            for pid in children.split_whitespace().filter_map(|p| p.parse::<libc::pid_t>().ok()) {
                if pid > 0 {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
        loop {
            let waited = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
            if waited == 0 {
                break;
            }
            if waited == -1 {
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::ECHILD) => return,
                    Some(libc::EINTR) => continue,
                    _ => break,
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start_child(
    socket: &UnixStream,
    program: &OsStr,
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<process::Child> {
    // Establish a subreaper before releasing the command, so a daemonized child
    // can never outlive the guard merely by changing session or process group.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    File::open("/proc/thread-self/children")?;
    // Inherited SIG_IGN would auto-reap children and invalidate the PID fence.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    if peer_closed(socket, 0) {
        return Err(io::Error::from_raw_os_error(libc::ECANCELED));
    }
    process::Command::new(program).args(args).process_group(0).spawn()
}

fn guard() -> io::Result<ExitStatus> {
    let mut args = env::args_os().skip(2);
    let mut descriptor = || {
        args.next()
            .and_then(|v| v.to_str()?.parse::<RawFd>().ok())
            .filter(|&fd| fd > 2)
            .ok_or_else(|| io::Error::other("Invalid workflow guard descriptor"))
    };
    let socket_fd = descriptor()?;
    let lock_fd = descriptor()?;
    if socket_fd == lock_fd {
        return Err(io::Error::other("Workflow guard descriptors must be distinct"));
    }
    close_on_exec(socket_fd, true)?;
    close_on_exec(lock_fd, true)?;
    let mut socket = unsafe { UnixStream::from_raw_fd(socket_fd) };
    let _lock = unsafe { File::from_raw_fd(lock_fd) };
    let program = args.next().ok_or_else(|| io::Error::other("No workflow command"))?;
    let child = start_child(&socket, &program, args);
    let errno = child.as_ref().err().map_or(0, |error| error.raw_os_error().unwrap_or(libc::EIO));
    if child.is_ok() {
        // The command, not the guard, must own the data pipes. In particular an
        // early stdin close by the command must not be masked by another reader.
        for fd in 0..=2 {
            unsafe { libc::close(fd) };
        }
    }
    let acknowledgment = socket.write_all(&errno.to_ne_bytes());
    let mut child = child?;
    let result = match acknowledgment {
        Ok(()) => loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if !peer_closed(&socket, 20) => (),
                Ok(None) => break Ok(ExitStatus::from_raw(libc::SIGKILL)),
                Err(e) => break Err(e),
            }
        },
        Err(e) => Err(e),
    };
    reap_tree();
    result
}

/// Internal re-entry of the verified backend executable, before Tokio or Clap.
#[doc(hidden)]
pub fn handle_workflow_guard() {
    if !env::args_os().nth(1).is_some_and(|arg| arg == ENTRY) {
        return;
    }
    match guard() {
        Ok(status) => {
            if let Some(signal) = status.signal() {
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
                process::exit(128 + signal);
            }
            process::exit(status.code().unwrap_or(125));
        }
        Err(_) => process::exit(125),
    }
}
