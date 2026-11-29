//! Playback-scoped Linux inhibitors. No desktop timeout settings are changed.
use tokio::sync::{oneshot, watch};

#[derive(Clone)]
pub(crate) struct Playback {
    count: watch::Sender<usize>,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            count: watch::channel(0).0,
        }
    }
}

impl Playback {
    pub(crate) fn lease(&self) -> Lease {
        Lease {
            count: self.count.clone(),
            playing: false,
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<usize> {
        self.count.subscribe()
    }
}

pub(crate) struct Lease {
    count: watch::Sender<usize>,
    playing: bool,
}

impl Lease {
    pub(crate) fn set_playing(&mut self, playing: bool) {
        if playing == self.playing {
            return;
        }
        self.count.send_modify(|count| {
            if playing {
                *count += 1;
            } else {
                *count -= 1;
            }
        });
        self.playing = playing;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.set_playing(false);
    }
}

/// Own OS inhibitors until shutdown or the last project stops requesting playback.
/// D-Bus failures are reported to the backend log, never converted into Play failures.
pub async fn run(playback: watch::Receiver<usize>, stop: oneshot::Receiver<()>) {
    drive(playback, stop, native::Inhibitors::acquire).await;
}

async fn drive<T: 'static>(
    mut playback: watch::Receiver<usize>,
    mut stop: oneshot::Receiver<()>,
    acquire: impl Fn() -> T + Send + 'static,
) {
    // sd-bus objects never leave this blocking owner. Queue publication and HTTP
    // handlers cannot be stalled by a slow or unavailable desktop/system bus.
    let (commands, receiver) = std::sync::mpsc::channel();
    let owner = tokio::task::spawn_blocking(move || {
        let mut inhibition = None;
        while let Ok(playing) = receiver.recv() {
            // Only the newest intent matters after a potentially slow bus call.
            let playing = receiver.try_iter().last().unwrap_or(playing);
            if playing && inhibition.is_none() {
                inhibition = Some(acquire());
            } else if !playing {
                inhibition = None;
            }
        }
        drop(inhibition);
    });
    let mut previous = None;
    loop {
        let playing = *playback.borrow_and_update() > 0;
        if previous != Some(playing) {
            if commands.send(playing).is_err() {
                break;
            }
            previous = Some(playing);
        }
        tokio::select! {
            biased;
            _ = &mut stop => break,
            changed = playback.changed() => {
                if changed.is_err() { break; }
            }
        }
    }
    let _ = commands.send(false);
    drop(commands);
    if let Err(error) = owner.await {
        eprintln!("Trackr idle/sleep inhibitor owner stopped unexpectedly: {error}");
    }
}

#[cfg(target_os = "linux")]
mod native {
    use std::{
        ffi::{c_char, c_int, c_void},
        io,
        os::fd::{BorrowedFd, OwnedFd},
        ptr,
    };

    // Opaque sd-bus objects are owned by RAII wrappers on one blocking thread.
    #[link(name = "systemd")]
    unsafe extern "C" {
        fn sd_bus_open_user(bus: *mut *mut c_void) -> c_int;
        fn sd_bus_open_system(bus: *mut *mut c_void) -> c_int;
        fn sd_bus_set_method_call_timeout(bus: *mut c_void, usec: u64) -> c_int;
        fn sd_bus_flush_close_unref(bus: *mut c_void) -> *mut c_void;
        fn sd_bus_message_unref(message: *mut c_void) -> *mut c_void;
        fn sd_bus_call_method(
            bus: *mut c_void,
            destination: *const c_char,
            path: *const c_char,
            interface: *const c_char,
            member: *const c_char,
            error: *mut c_void,
            reply: *mut *mut c_void,
            types: *const c_char,
            ...
        ) -> c_int;
        fn sd_bus_message_read(message: *mut c_void, types: *const c_char, ...) -> c_int;
    }

    fn checked(result: c_int) -> io::Result<()> {
        if result < 0 {
            Err(io::Error::from_raw_os_error(-result))
        } else {
            Ok(())
        }
    }

    struct Bus(*mut c_void);
    impl Bus {
        fn open(user: bool) -> io::Result<Self> {
            let mut bus = Self(ptr::null_mut());
            // SAFETY: the out pointer is valid; a successful call gives this
            // wrapper one bus reference. Even partial failures are closed by Drop.
            unsafe {
                checked(if user {
                    sd_bus_open_user(&mut bus.0)
                } else {
                    sd_bus_open_system(&mut bus.0)
                })?;
                checked(sd_bus_set_method_call_timeout(bus.0, 2_000_000))?;
            }
            Ok(bus)
        }
    }
    impl Drop for Bus {
        fn drop(&mut self) {
            // SAFETY: the pointer is either null or our sole owned reference.
            // Disconnecting releases all ScreenSaver cookies owned by this client.
            unsafe { sd_bus_flush_close_unref(self.0) };
        }
    }

    struct Message(*mut c_void);
    impl Drop for Message {
        fn drop(&mut self) {
            // SAFETY: null is accepted; otherwise this is our owned reply.
            unsafe { sd_bus_message_unref(self.0) };
        }
    }

    pub(super) struct Inhibitors {
        _screen: Option<Bus>,
        _sleep: Option<OwnedFd>,
    }

    impl Inhibitors {
        pub(super) fn acquire() -> Self {
            let screen = screen_inhibitor()
                .map_err(|error| {
                    eprintln!("Trackr cannot inhibit Linux idle screen locking: {error}");
                })
                .ok();
            let sleep = sleep_inhibitor()
                .map_err(|error| {
                    eprintln!("Trackr cannot inhibit Linux idle/sleep: {error}");
                })
                .ok();
            Self {
                _screen: screen,
                _sleep: sleep,
            }
        }
    }

    fn screen_inhibitor() -> io::Result<Bus> {
        let bus = Bus::open(true)?;
        let mut reply = Message(ptr::null_mut());
        let mut cookie: u32 = 0;
        // SAFETY: all strings are static C strings, signatures match the string
        // arguments and u32 reply. The bus and reply stay owned throughout.
        unsafe {
            checked(sd_bus_call_method(
                bus.0,
                c"org.freedesktop.ScreenSaver".as_ptr(),
                c"/org/freedesktop/ScreenSaver".as_ptr(),
                c"org.freedesktop.ScreenSaver".as_ptr(),
                c"Inhibit".as_ptr(),
                ptr::null_mut(),
                &mut reply.0,
                c"ss".as_ptr(),
                c"Trackr".as_ptr(),
                c"Trackr playback is enabled".as_ptr(),
            ))?;
            if sd_bus_message_read(reply.0, c"u".as_ptr(), &mut cookie as *mut u32) <= 0 {
                return Err(io::Error::other(
                    "ScreenSaver returned no inhibition cookie",
                ));
            }
        }
        Ok(bus)
    }

    fn sleep_inhibitor() -> io::Result<OwnedFd> {
        let bus = Bus::open(false)?;
        let mut reply = Message(ptr::null_mut());
        let mut fd: c_int = -1;
        // SAFETY: the ssss signature matches four C string arguments. The h reply
        // borrows a descriptor from the message; clone it before dropping reply.
        unsafe {
            checked(sd_bus_call_method(
                bus.0,
                c"org.freedesktop.login1".as_ptr(),
                c"/org/freedesktop/login1".as_ptr(),
                c"org.freedesktop.login1.Manager".as_ptr(),
                c"Inhibit".as_ptr(),
                ptr::null_mut(),
                &mut reply.0,
                c"ssss".as_ptr(),
                c"idle:sleep".as_ptr(),
                c"Trackr".as_ptr(),
                c"Trackr playback is enabled".as_ptr(),
                c"block".as_ptr(),
            ))?;
            if sd_bus_message_read(reply.0, c"h".as_ptr(), &mut fd as *mut c_int) <= 0 || fd < 0 {
                return Err(io::Error::other("login1 returned no inhibition descriptor"));
            }
            // FromRawFd is deliberately not used: the reply owns the original.
            BorrowedFd::borrow_raw(fd).try_clone_to_owned()
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod native {
    pub(super) struct Inhibitors;
    impl Inhibitors {
        pub(super) fn acquire() -> Self {
            eprintln!("Trackr idle/sleep inhibition is available only on Linux");
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Held(tokio::sync::mpsc::UnboundedSender<bool>);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.send(false).unwrap();
        }
    }

    #[tokio::test]
    async fn inhibition_spans_all_playing_workspaces_and_releases_on_shutdown() {
        let playback = Playback::default();
        let mut first = playback.lease();
        let mut second = playback.lease();
        let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let monitor = tokio::spawn(drive(playback.subscribe(), stopped, move || {
            events.send(true).unwrap();
            Held(events.clone())
        }));
        first.set_playing(true);
        assert_eq!(observed.recv().await, Some(true));
        second.set_playing(true);
        first.set_playing(false);
        // Pausing one project cannot release another project's inhibitor.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), observed.recv())
                .await
                .is_err()
        );
        drop(second);
        assert_eq!(observed.recv().await, Some(false));
        first.set_playing(true);
        assert_eq!(observed.recv().await, Some(true));
        stop.send(()).unwrap();
        monitor.await.unwrap();
        assert_eq!(observed.recv().await, Some(false));
    }
}
