//! Lightweight local Unix-socket handoff between ReIsland and ReCircles so
//! launching Wi-Fi, Bluetooth, Notifications, or Clipboard morphs ReIsland's
//! glass shell seamlessly into ReCircles, keeps ReIsland invisible while
//! ReCircles is open, and morphs ReCircles back into ReIsland's compact pill on close.

use std::cell::{Cell, RefCell};
use std::env;
use std::fs::{self, DirBuilder};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gtk::glib;

pub const MORPH_ENV_VAR: &str = "REISLAND_MORPH";

const HANDOFF_TIMEOUT_MS: u64 = 2_000;
const CHILD_POLL_MS: u64 = 200;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Glass shell rectangle in global logical screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MorphRect {
    pub cx: f64,
    pub cy: f64,
    pub width: f64,
    pub height: f64,
    pub radius: f64,
}

impl MorphRect {
    fn encode(self) -> String {
        format!(
            "{:.2},{:.2},{:.2},{:.2},{:.2}",
            self.cx, self.cy, self.width, self.height, self.radius
        )
    }

    fn format_pill_reply(self) -> String {
        format!(
            "pill {:.2} {:.2} {:.2} {:.2} {:.2}\n",
            self.cx, self.cy, self.width, self.height, self.radius
        )
    }
}

/// Encode the `REISLAND_MORPH` environment variable value passed to ReCircles.
pub fn encode_env(from: MorphRect, pill: MorphRect, animate: bool, socket_path: &Path) -> String {
    format!(
        "v1;{};{};{};{}",
        from.encode(),
        pill.encode(),
        u8::from(animate),
        socket_path.display()
    )
}

pub struct HandoffCallbacks {
    pub on_hide: Box<dyn Fn()>,
    pub on_closing: Box<dyn Fn() -> MorphRect>,
    pub on_reveal: Box<dyn Fn(RevealAck)>,
    pub on_aborted: Box<dyn Fn(Option<i32>)>,
}

/// Deferred acknowledgement written back to ReCircles once ReIsland has painted
/// its first revealed compact-pill frame so the surface swap has zero blank gap.
pub struct RevealAck {
    stream: Option<UnixStream>,
}

impl RevealAck {
    pub fn send(mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(25)));
            let _ = stream.write_all(b"revealed\n");
            let _ = stream.flush();
        }
    }
}

impl Drop for RevealAck {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(25)));
            let _ = stream.write_all(b"revealed\n");
            let _ = stream.flush();
        }
    }
}

struct SessionInner {
    socket_path: PathBuf,
    listener: RefCell<Option<UnixListener>>,
    listener_watch: RefCell<Option<glib::SourceId>>,
    client_watch: RefCell<Option<glib::SourceId>>,
    timeout_source: RefCell<Option<glib::SourceId>>,
    child_watch: RefCell<Option<glib::SourceId>>,
    child: RefCell<Option<Child>>,
    connected: Cell<bool>,
    hid_island: Cell<bool>,
    finished: Cell<bool>,
    callbacks: RefCell<Option<HandoffCallbacks>>,
}

impl SessionInner {
    fn cleanup_sources(&self) {
        if let Some(src) = self.listener_watch.borrow_mut().take() {
            src.remove();
        }
        if let Some(src) = self.client_watch.borrow_mut().take() {
            src.remove();
        }
        if let Some(src) = self.timeout_source.borrow_mut().take() {
            src.remove();
        }
        if let Some(src) = self.child_watch.borrow_mut().take() {
            src.remove();
        }
        self.listener.borrow_mut().take();
        let _ = fs::remove_file(&self.socket_path);
    }

    fn abort(&self, exit_code: Option<i32>) {
        if self.finished.replace(true) {
            return;
        }
        self.cleanup_sources();
        if let Some(cb) = self.callbacks.borrow_mut().take() {
            (cb.on_aborted)(exit_code);
        }
    }

    fn complete_reveal(&self, stream: UnixStream) {
        if self.finished.replace(true) {
            return;
        }
        // Keep the child reaper alive briefly if child hasn't exited yet, or reap lazily.
        if let Some(src) = self.listener_watch.borrow_mut().take() {
            src.remove();
        }
        if let Some(src) = self.client_watch.borrow_mut().take() {
            src.remove();
        }
        if let Some(src) = self.timeout_source.borrow_mut().take() {
            src.remove();
        }
        self.listener.borrow_mut().take();
        let _ = fs::remove_file(&self.socket_path);
        if let Some(cb) = self.callbacks.borrow_mut().take() {
            (cb.on_reveal)(RevealAck {
                stream: Some(stream),
            });
        }
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        self.cleanup_sources();
    }
}

pub struct HandoffSession {
    inner: Rc<SessionInner>,
}

impl HandoffSession {
    /// Prepare a one-shot Unix socket listener and return `(session, env_value)`.
    /// Call [`HandoffSession::attach_child`] right after spawning ReCircles.
    pub fn prepare(
        from: MorphRect,
        pill: MorphRect,
        animate: bool,
        callbacks: HandoffCallbacks,
    ) -> std::io::Result<(Self, String)> {
        let dir = runtime_socket_dir();
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let seq = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let socket_path = dir.join(format!("morph-{}-{seq}.sock", std::process::id()));
        match fs::remove_file(&socket_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        let env_val = encode_env(from, pill, animate, &socket_path);

        let inner = Rc::new(SessionInner {
            socket_path,
            listener: RefCell::new(Some(listener)),
            listener_watch: RefCell::new(None),
            client_watch: RefCell::new(None),
            timeout_source: RefCell::new(None),
            child_watch: RefCell::new(None),
            child: RefCell::new(None),
            connected: Cell::new(false),
            hid_island: Cell::new(false),
            finished: Cell::new(false),
            callbacks: RefCell::new(Some(callbacks)),
        });

        let fd = inner
            .listener
            .borrow()
            .as_ref()
            .expect("listener just bound")
            .as_raw_fd();
        let weak = Rc::downgrade(&inner);
        let watch = glib::source::unix_fd_add_local(
            fd,
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, _| {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if inner.finished.get() {
                    return glib::ControlFlow::Break;
                }
                let accepted = inner
                    .listener
                    .borrow()
                    .as_ref()
                    .map(|l| l.accept());
                match accepted {
                    Some(Ok((stream, _))) => {
                        inner.connected.set(true);
                        inner.listener_watch.borrow_mut().take();
                        inner.listener.borrow_mut().take();
                        let _ = fs::remove_file(&inner.socket_path);
                        attach_client(&inner, stream);
                        glib::ControlFlow::Break
                    }
                    Some(Err(err)) if err.kind() == ErrorKind::WouldBlock => {
                        glib::ControlFlow::Continue
                    }
                    _ => {
                        inner.abort(None);
                        glib::ControlFlow::Break
                    }
                }
            },
        );
        *inner.listener_watch.borrow_mut() = Some(watch);

        // Failsafe: if ReCircles never connects or hides within HANDOFF_TIMEOUT_MS
        // (e.g. an older binary that ignores REISLAND_MORPH), restore ReIsland cleanly.
        let weak_timeout = Rc::downgrade(&inner);
        let timeout =
            glib::timeout_add_local_once(Duration::from_millis(HANDOFF_TIMEOUT_MS), move || {
                if let Some(inner) = weak_timeout.upgrade() {
                    inner.timeout_source.borrow_mut().take();
                    if !inner.finished.get() && !inner.hid_island.get() {
                        inner.abort(None);
                    }
                }
            });
        *inner.timeout_source.borrow_mut() = Some(timeout);

        Ok((Self { inner }, env_val))
    }

    pub fn attach_child(&self, child: Child) {
        *self.inner.child.borrow_mut() = Some(child);
        let weak = Rc::downgrade(&self.inner);
        let src = glib::timeout_add_local(Duration::from_millis(CHILD_POLL_MS), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let exited = {
                let mut slot = inner.child.borrow_mut();
                match slot.as_mut().map(Child::try_wait) {
                    Some(Ok(Some(status))) => {
                        slot.take();
                        Some(status.code())
                    }
                    Some(Ok(None)) => None,
                    Some(Err(_)) | None => {
                        slot.take();
                        Some(None)
                    }
                }
            };
            if let Some(code) = exited {
                inner.child_watch.borrow_mut().take();
                if !inner.finished.get() {
                    inner.abort(code);
                }
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.inner.child_watch.borrow_mut() = Some(src);
    }

    pub fn is_finished(&self) -> bool {
        self.inner.finished.get()
    }
}

fn attach_client(inner: &Rc<SessionInner>, stream: UnixStream) {
    if stream.set_nonblocking(true).is_err() {
        inner.abort(None);
        return;
    }
    let fd = stream.as_raw_fd();
    let reader = RefCell::new(BufReader::new(stream));
    let pending = RefCell::new(String::new());
    let weak = Rc::downgrade(inner);

    let watch = glib::source::unix_fd_add_local(
        fd,
        glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
        move |_, cond| {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if inner.finished.get() {
                return glib::ControlFlow::Break;
            }
            let mut eof = false;
            let mut lines = Vec::new();
            {
                let mut reader = reader.borrow_mut();
                let mut buf = pending.borrow_mut();
                loop {
                    match reader.read_line(&mut buf) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(_) => {
                            if buf.ends_with('\n') {
                                let line = std::mem::take(&mut *buf);
                                lines.push(line);
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    }
                }
            }

            for line in lines {
                match line.trim() {
                    "hide" => {
                        if !inner.hid_island.replace(true) {
                            if let Some(t) = inner.timeout_source.borrow_mut().take() {
                                t.remove();
                            }
                            if let Some(cb) = inner.callbacks.borrow().as_ref() {
                                (cb.on_hide)();
                            }
                        }
                    }
                    "closing" => {
                        let pill = inner
                            .callbacks
                            .borrow()
                            .as_ref()
                            .map(|cb| (cb.on_closing)());
                        if let Some(pill) = pill {
                            let reply = pill.format_pill_reply();
                            let mut r = reader.borrow_mut();
                            let _ = r.get_mut().write_all(reply.as_bytes());
                            let _ = r.get_mut().flush();
                        }
                    }
                    "reveal" => {
                        let stream_clone = reader.borrow().get_ref().try_clone();
                        inner.client_watch.borrow_mut().take();
                        if let Ok(ack_stream) = stream_clone {
                            inner.complete_reveal(ack_stream);
                        } else if !inner.finished.replace(true) {
                            inner.cleanup_sources();
                            if let Some(cb) = inner.callbacks.borrow_mut().take() {
                                (cb.on_reveal)(RevealAck { stream: None });
                            }
                        }
                        return glib::ControlFlow::Break;
                    }
                    _ => {}
                }
            }

            if eof || cond.contains(glib::IOCondition::HUP) || cond.contains(glib::IOCondition::ERR)
            {
                inner.client_watch.borrow_mut().take();
                inner.abort(None);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        },
    );
    *inner.client_watch.borrow_mut() = Some(watch);
}

fn runtime_socket_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("reisland"))
        .unwrap_or_else(|| env::temp_dir().join("reisland"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_morph_env_and_pill_reply_cleanly() {
        let from = MorphRect {
            cx: 960.0,
            cy: 146.0,
            width: 372.0,
            height: 268.0,
            radius: 24.0,
        };
        let pill = MorphRect {
            cx: 960.0,
            cy: 37.0,
            width: 86.0,
            height: 50.0,
            radius: 25.0,
        };
        let encoded = encode_env(from, pill, true, Path::new("/run/user/1000/reisland/m.sock"));
        assert_eq!(
            encoded,
            "v1;960.00,146.00,372.00,268.00,24.00;960.00,37.00,86.00,50.00,25.00;1;/run/user/1000/reisland/m.sock"
        );
        assert_eq!(
            pill.format_pill_reply(),
            "pill 960.00 37.00 86.00 50.00 25.00\n"
        );
    }
}
