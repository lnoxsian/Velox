use crate::app::app::{CustomEvent, EventLoopProxy, TrySendEventError};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_IPC_PAYLOAD_SIZE: usize = 64 * 1024;
pub const MAX_IPC_RESPONSE_SIZE: usize = 4 * 1024;
pub const MAX_IPC_INFLIGHT_BYTES: usize = 1024 * 1024;
const MAX_IPC_FAST_CONTROL_BYTES: usize = 1024;
const MAX_IPC_FAST_RESERVE_BYTES: usize = 64 * 1024;

pub const MAX_IPC_WORKING_DIR_BYTES: usize = 4096;
pub const MAX_IPC_TITLE_BYTES: usize = 1024;
pub const MAX_IPC_COMMAND_ARGS: usize = 128;
pub const MAX_IPC_COMMAND_ARG_BYTES: usize = 4096;
pub const MAX_IPC_COMMAND_TOTAL_BYTES: usize = 32 * 1024;

const IPC_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ACTIVE_IPC_CLIENTS: usize = 64;
const IPC_POLL_SLICE_MS: u64 = 250;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum IpcMessage {
    CreateWindow {
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        title: Option<String>,
        hold: Option<bool>,
    },
    CreateTab {
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        title: Option<String>,
        hold: Option<bool>,
    },
    Ping,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum IpcResponse {
    Ok,
    Error(String),
}

pub fn socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("VELOX_IPC_SOCKET") {
        return PathBuf::from(path);
    }

    let display_suffix = std::env::var("WAYLAND_DISPLAY")
        .or_else(|_| std::env::var("DISPLAY"))
        .map(|d| {
            let sanitized: String = d
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { '_' })
                .collect();
            format!("-{}", sanitized)
        })
        .unwrap_or_default();

    let sock_name = format!("velox-ipc{}.sock", display_suffix);

    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let mut path = PathBuf::from(runtime_dir);
        path.push(sock_name);
        return path;
    }

    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/velox-ipc-{}{}.sock", uid, display_suffix))
}

pub fn send_ipc_message(msg: &IpcMessage) -> Result<IpcResponse, String> {
    send_ipc_message_to(&socket_path(), msg)
}

pub fn send_ipc_message_to(path: &Path, msg: &IpcMessage) -> Result<IpcResponse, String> {
    send_ipc_message_to_with_timeout(path, msg, Duration::from_secs(2))
}

pub fn send_ipc_message_to_with_timeout(
    path: &Path,
    msg: &IpcMessage,
    timeout: Duration,
) -> Result<IpcResponse, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
    send_ipc_message_on_stream(&mut stream, msg, timeout)
}

fn send_ipc_message_on_stream(
    stream: &mut UnixStream,
    msg: &IpcMessage,
    timeout: Duration,
) -> Result<IpcResponse, String> {
    validate_ipc_message(msg)?;

    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;

    let payload = bincode::serialize(msg).map_err(|e| e.to_string())?;
    validate_payload_len(payload.len())?;
    let len = payload.len() as u32;

    stream
        .write_all(&len.to_be_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(&payload).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut len_bytes = [0u8; 4];
    stream
        .read_exact(&mut len_bytes)
        .map_err(|e| e.to_string())?;
    let resp_len = u32::from_be_bytes(len_bytes) as usize;
    validate_response_len(resp_len)?;

    let mut resp_payload = vec![0u8; resp_len];
    stream
        .read_exact(&mut resp_payload)
        .map_err(|e| e.to_string())?;

    let resp: IpcResponse = bincode::deserialize(&resp_payload).map_err(|e| e.to_string())?;
    Ok(resp)
}

struct StartupLockGuard {
    _file: File,
}

fn startup_lock_path(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn acquire_startup_lock(socket_path: &Path) -> Result<StartupLockGuard, String> {
    if let Some(parent) = socket_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = startup_lock_path(socket_path);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("Failed to open IPC startup lock {:?}: {}", lock_path, e))?;

    loop {
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if ret == 0 {
            return Ok(StartupLockGuard { _file: file });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(format!(
                "Failed to acquire IPC startup lock {:?}: {}",
                lock_path, err
            ));
        }
    }
}

enum SocketProbeStatus {
    NotPresent,
    Alive,
    Stale,
    Unknown(String),
}

fn probe_socket_status(path: &Path, timeout: Duration) -> SocketProbeStatus {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return SocketProbeStatus::Unknown(
                    "path exists and is not a Unix domain socket".to_string(),
                );
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return SocketProbeStatus::NotPresent,
        Err(e) => return SocketProbeStatus::Unknown(format!("metadata error: {}", e)),
    }

    let mut stream = match UnixStream::connect(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => return SocketProbeStatus::Stale,
        Err(e) if e.kind() == ErrorKind::NotFound => return SocketProbeStatus::NotPresent,
        Err(e) => return SocketProbeStatus::Unknown(format!("connect failed: {}", e)),
    };

    match send_ipc_message_on_stream(&mut stream, &IpcMessage::Ping, timeout) {
        Ok(_) => SocketProbeStatus::Alive,
        Err(err) => SocketProbeStatus::Unknown(format!("ping failed: {}", err)),
    }
}

fn create_wake_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [-1i32; 2];
    let res = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if res != 0 {
        return Err(format!(
            "Failed to create IPC wake pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub struct IpcListenerHandle {
    running: Arc<AtomicBool>,
    socket_path: PathBuf,
    bound_inode: Option<(u64, u64)>,
    wake_write_fd: Option<OwnedFd>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl IpcListenerHandle {
    pub fn shutdown(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(ref wfd) = self.wake_write_fd {
            let _ = unsafe {
                libc::write(wfd.as_raw_fd(), b"1".as_ptr() as *const libc::c_void, 1)
            };
        }
        let should_unlink = match (self.bound_inode, fs::symlink_metadata(&self.socket_path)) {
            (Some((dev, ino)), Ok(meta)) => meta.dev() == dev && meta.ino() == ino,
            (None, Ok(_)) => true,
            (_, Err(_)) => false,
        };
        if should_unlink {
            let _ = fs::remove_file(&self.socket_path);
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        self.wake_write_fd = None;
    }
}

impl Drop for IpcListenerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn start_ipc_server(proxy: EventLoopProxy) -> Result<IpcListenerHandle, String> {
    start_ipc_server_at(proxy, socket_path())
}

pub fn start_ipc_server_at(
    proxy: EventLoopProxy,
    path: PathBuf,
) -> Result<IpcListenerHandle, String> {
    let _lock = acquire_startup_lock(&path)?;

    match probe_socket_status(&path, IPC_PROBE_TIMEOUT) {
        SocketProbeStatus::NotPresent => {}
        SocketProbeStatus::Alive => {
            return Err("An active Velox IPC server is already running.".to_string());
        }
        SocketProbeStatus::Stale => {
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(format!(
                    "Failed to remove stale IPC socket {:?}: {}",
                    path, e
                ));
            }
        }
        SocketProbeStatus::Unknown(reason) => {
            return Err(format!(
                "IPC socket {:?} status unknown ({}); refusing to unlink",
                path, reason
            ));
        }
    }

    if let Some(parent) = path.parent() {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent).map_err(|e| {
            format!("Failed to create IPC socket parent directory {:?}: {}", parent, e)
        })?;
    }

    struct BoundSocketGuard<'a> {
        path: &'a Path,
        inode: Option<(u64, u64)>,
        armed: bool,
    }
    impl Drop for BoundSocketGuard<'_> {
        fn drop(&mut self) {
            if self.armed
                && let Ok(meta) = fs::symlink_metadata(self.path)
                && self.inode == Some((meta.dev(), meta.ino()))
            {
                let _ = fs::remove_file(self.path);
            }
        }
    }

    let listener = UnixListener::bind(&path)
        .map_err(|e| format!("Failed to bind IPC socket {:?}: {}", path, e))?;

    let bound_inode = fs::symlink_metadata(&path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    let mut socket_guard = BoundSocketGuard {
        path: &path,
        inode: bound_inode,
        armed: true,
    };

    // Set socket permissions to read/write for owner only (0o600)
    let permissions = fs::Permissions::from_mode(0o600);
    fs::set_permissions(&path, permissions)
        .map_err(|e| format!("Failed to set permissions on IPC socket {:?}: {}", path, e))?;

    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set nonblocking listener: {}", e))?;

    let (wake_read_fd, wake_write_fd) = create_wake_pipe()?;
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();
    let socket_path_clone = path.clone();

    let join_handle = thread::Builder::new()
        .name("velox-ipc".to_string())
        .spawn(move || {
            run_ipc_server_loop(listener, wake_read_fd, running_clone, proxy);
        })
        .map_err(|e| format!("Failed to spawn IPC listener thread: {}", e))?;

    socket_guard.armed = false;

    log::info!("Velox single-instance IPC server listening on {:?}", path);

    Ok(IpcListenerHandle {
        running,
        socket_path: socket_path_clone,
        bound_inode,
        wake_write_fd: Some(wake_write_fd),
        join_handle: Some(join_handle),
    })
}

#[derive(Debug, Default)]
struct IpcByteBudget {
    general_bytes: usize,
    fast_bytes: usize,
}

impl IpcByteBudget {
    #[inline]
    fn limit(is_fast: bool) -> usize {
        if is_fast {
            MAX_IPC_FAST_RESERVE_BYTES
        } else {
            MAX_IPC_INFLIGHT_BYTES
        }
    }

    #[inline]
    fn current(&self, is_fast: bool) -> usize {
        if is_fast {
            self.fast_bytes
        } else {
            self.general_bytes
        }
    }

    #[inline]
    fn available(&self, is_fast: bool) -> usize {
        Self::limit(is_fast).saturating_sub(self.current(is_fast))
    }

    #[inline]
    fn try_reserve(&mut self, is_fast: bool, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let slot = if is_fast {
            &mut self.fast_bytes
        } else {
            &mut self.general_bytes
        };
        let Some(next) = slot.checked_add(bytes) else {
            return false;
        };
        if next > Self::limit(is_fast) {
            return false;
        }
        *slot = next;
        true
    }

    #[inline]
    fn release(&mut self, is_fast: bool, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let slot = if is_fast {
            &mut self.fast_bytes
        } else {
            &mut self.general_bytes
        };
        *slot = slot.saturating_sub(bytes);
    }

    #[cfg(test)]
    #[inline]
    fn total(&self) -> usize {
        self.general_bytes.saturating_add(self.fast_bytes)
    }
}

enum ClientState {
    ReadingHeader { buf: [u8; 4], pos: usize },
    ReadingBody { buf: Vec<u8>, expected_len: usize },
    Writing { buf: Vec<u8>, pos: usize },
}

struct ClientConn {
    stream: UnixStream,
    deadline: Instant,
    state: ClientState,
    is_fast: bool,
    accounted_bytes: usize,
}

impl ClientConn {
    fn new(stream: UnixStream, now: Instant) -> Self {
        Self {
            stream,
            deadline: now + IPC_CLIENT_TIMEOUT,
            state: ClientState::ReadingHeader {
                buf: [0u8; 4],
                pos: 0,
            },
            is_fast: true,
            accounted_bytes: 0,
        }
    }

    #[inline]
    fn release_accounting(&mut self, budget: &mut IpcByteBudget) {
        budget.release(self.is_fast, self.accounted_bytes);
        self.accounted_bytes = 0;
    }

    fn transition_to_writing(&mut self, budget: &mut IpcByteBudget, resp_frame: Vec<u8>) -> bool {
        self.release_accounting(budget);
        let new_len = resp_frame.len();
        let new_is_fast = new_len <= MAX_IPC_FAST_CONTROL_BYTES;
        if !budget.try_reserve(new_is_fast, new_len) {
            return false;
        }
        self.is_fast = new_is_fast;
        self.accounted_bytes = new_len;
        self.state = ClientState::Writing {
            buf: resp_frame,
            pos: 0,
        };
        true
    }

    fn poll_events(&self) -> libc::c_short {
        match self.state {
            ClientState::ReadingHeader { .. } | ClientState::ReadingBody { .. } => libc::POLLIN,
            ClientState::Writing { .. } => libc::POLLOUT,
        }
    }

    /// Drives the connection state machine non-blockingly while enforcing the server-wide
    /// in-flight byte budget. Returns `true` if the connection should remain open and
    /// `false` if finished, errored, rejected, or closed by peer.
    fn drive(&mut self, proxy: &EventLoopProxy, budget: &mut IpcByteBudget) -> bool {
        loop {
            match &mut self.state {
                ClientState::ReadingHeader { buf, pos } => {
                    match self.stream.read(&mut buf[*pos..]) {
                        Ok(0) => return false,
                        Ok(n) => {
                            *pos += n;
                            if *pos == 4 {
                                let payload_len = u32::from_be_bytes(*buf) as usize;
                                if validate_payload_len(payload_len).is_err() {
                                    return false;
                                }
                                self.is_fast = payload_len <= MAX_IPC_FAST_CONTROL_BYTES;
                                self.accounted_bytes = 0;
                                self.state = ClientState::ReadingBody {
                                    buf: Vec::with_capacity(payload_len.min(4096)),
                                    expected_len: payload_len,
                                };
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => return false,
                    }
                }
                ClientState::ReadingBody { buf, expected_len } => {
                    let remaining = expected_len.saturating_sub(buf.len());
                    if remaining == 0 {
                        let Ok(resp_frame) = dispatch_ipc_payload(buf, proxy) else {
                            return false;
                        };
                        if !self.transition_to_writing(budget, resp_frame) {
                            return false;
                        }
                        continue;
                    }
                    let avail = budget.available(self.is_fast);
                    if avail == 0 {
                        let Ok(resp_frame) = encode_response(&IpcResponse::Error(
                            "Server busy: IPC buffer budget exceeded".to_string(),
                        )) else {
                            return false;
                        };
                        if !self.transition_to_writing(budget, resp_frame) {
                            return false;
                        }
                        continue;
                    }
                    let mut tmp = [0u8; 8192];
                    let to_read = remaining.min(tmp.len()).min(avail);
                    match self.stream.read(&mut tmp[..to_read]) {
                        Ok(0) => return false,
                        Ok(n) => {
                            if !budget.try_reserve(self.is_fast, n) {
                                return false;
                            }
                            self.accounted_bytes = self.accounted_bytes.saturating_add(n);
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.len() == *expected_len {
                                let Ok(resp_frame) = dispatch_ipc_payload(buf, proxy) else {
                                    return false;
                                };
                                if !self.transition_to_writing(budget, resp_frame) {
                                    return false;
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => return false,
                    }
                }
                ClientState::Writing { buf, pos } => match self.stream.write(&buf[*pos..]) {
                    Ok(0) => return false,
                    Ok(n) => {
                        *pos += n;
                        if *pos == buf.len() {
                            let _ = self.stream.flush();
                            return false;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => return false,
                },
            }
        }
    }
}

fn drain_wake_pipe(wake_read_fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe {
            libc::read(
                wake_read_fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n <= 0 {
            break;
        }
    }
}

fn run_ipc_server_loop(
    listener: UnixListener,
    wake_read_fd: OwnedFd,
    running: Arc<AtomicBool>,
    proxy: EventLoopProxy,
) {
    let mut clients: Vec<ClientConn> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(MAX_ACTIVE_IPC_CLIENTS + 2);
    let mut budget = IpcByteBudget::default();

    while running.load(Ordering::SeqCst) {
        let now = Instant::now();
        let mut i = 0usize;
        while i < clients.len() {
            if now >= clients[i].deadline {
                let mut expired = clients.swap_remove(i);
                expired.release_accounting(&mut budget);
            } else {
                i += 1;
            }
        }

        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: wake_read_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });

        let poll_listener = clients.len() < MAX_ACTIVE_IPC_CLIENTS;
        if poll_listener {
            pollfds.push(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let client_pfd_start = pollfds.len();
        for conn in &clients {
            pollfds.push(libc::pollfd {
                fd: conn.stream.as_raw_fd(),
                events: conn.poll_events(),
                revents: 0,
            });
        }

        let timeout_ms = clients
            .iter()
            .map(|c| {
                c.deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, IPC_POLL_SLICE_MS as u128) as libc::c_int
            })
            .min()
            .unwrap_or(IPC_POLL_SLICE_MS as libc::c_int);

        let ret = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        if (pollfds[0].revents & libc::POLLIN) != 0 {
            drain_wake_pipe(&wake_read_fd);
            if !running.load(Ordering::SeqCst) {
                break;
            }
        }

        // Drive existing clients first so completed ones free slots and budget immediately.
        let mut idx = 0usize;
        while idx < clients.len() {
            let revents = pollfds[client_pfd_start + idx].revents;
            let keep = if (revents & (libc::POLLIN | libc::POLLOUT)) != 0 {
                clients[idx].drive(&proxy, &mut budget)
            } else {
                (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0
            };
            if keep {
                idx += 1;
            } else {
                let mut removed = clients.swap_remove(idx);
                removed.release_accounting(&mut budget);
                let last_pfd_idx = client_pfd_start + clients.len();
                if idx < clients.len() {
                    pollfds[client_pfd_start + idx] = pollfds[last_pfd_idx];
                }
            }
        }

        if poll_listener && (pollfds[1].revents & libc::POLLIN) != 0 {
            while clients.len() < MAX_ACTIVE_IPC_CLIENTS {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(true).is_err() {
                            continue;
                        }
                        let mut conn = ClientConn::new(stream, Instant::now());
                        if conn.drive(&proxy, &mut budget) {
                            clients.push(conn);
                        } else {
                            conn.release_accounting(&mut budget);
                        }
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(5));
                        break;
                    }
                }
            }
        }
    }
}

fn validate_payload_len(payload_len: usize) -> Result<(), String> {
    if payload_len == 0 {
        return Err("IPC payload length cannot be zero".to_string());
    }
    if payload_len > MAX_IPC_PAYLOAD_SIZE {
        return Err(format!(
            "IPC payload exceeded max allowed size: {} bytes",
            payload_len
        ));
    }
    Ok(())
}

fn validate_response_len(resp_len: usize) -> Result<(), String> {
    if resp_len == 0 {
        return Err("IPC response length cannot be zero".to_string());
    }
    if resp_len > MAX_IPC_RESPONSE_SIZE {
        return Err(format!(
            "IPC response exceeded max allowed size: {} bytes",
            resp_len
        ));
    }
    Ok(())
}

fn validate_ipc_message(msg: &IpcMessage) -> Result<(), String> {
    match msg {
        IpcMessage::Ping => Ok(()),
        IpcMessage::CreateWindow {
            working_directory,
            command,
            title,
            ..
        }
        | IpcMessage::CreateTab {
            working_directory,
            command,
            title,
            ..
        } => {
            if let Some(dir) = working_directory
                && dir.len() > MAX_IPC_WORKING_DIR_BYTES
            {
                return Err(format!(
                    "IPC working_directory exceeded max allowed size: {} bytes",
                    dir.len()
                ));
            }
            if let Some(cmd) = command {
                if cmd.len() > MAX_IPC_COMMAND_ARGS {
                    return Err(format!(
                        "IPC command exceeded max allowed arg count: {}",
                        cmd.len()
                    ));
                }
                let mut total_bytes = 0usize;
                for arg in cmd {
                    if arg.len() > MAX_IPC_COMMAND_ARG_BYTES {
                        return Err(format!(
                            "IPC command arg exceeded max allowed size: {} bytes",
                            arg.len()
                        ));
                    }
                    total_bytes = total_bytes.saturating_add(arg.len());
                    if total_bytes > MAX_IPC_COMMAND_TOTAL_BYTES {
                        return Err(format!(
                            "IPC command exceeded max total size: {} bytes",
                            total_bytes
                        ));
                    }
                }
            }
            if let Some(t) = title
                && t.len() > MAX_IPC_TITLE_BYTES
            {
                return Err(format!(
                    "IPC title exceeded max allowed size: {} bytes",
                    t.len()
                ));
            }
            Ok(())
        }
    }
}

struct WireCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> WireCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let &b = self
            .bytes
            .get(self.pos)
            .ok_or_else(|| "Truncated IPC payload".to_string())?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u32_le(&mut self) -> Result<u32, String> {
        let end = self
            .pos
            .checked_add(4)
            .ok_or_else(|| "IPC payload overflow".to_string())?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| "Truncated IPC variant tag".to_string())?;
        self.pos = end;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64, String> {
        let end = self
            .pos
            .checked_add(8)
            .ok_or_else(|| "IPC payload overflow".to_string())?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| "Truncated IPC length prefix".to_string())?;
        self.pos = end;
        Ok(u64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    fn skip(&mut self, len: usize) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "IPC payload length overflow".to_string())?;
        if end > self.bytes.len() {
            return Err("Truncated IPC field body".to_string());
        }
        self.pos = end;
        Ok(())
    }

    fn skip_opt_string(&mut self, max_len: usize, field: &str) -> Result<(), String> {
        match self.read_u8()? {
            0 => Ok(()),
            1 => {
                let len = self.read_u64_le()?;
                if len > max_len as u64 {
                    return Err(format!(
                        "IPC {field} exceeded max allowed size: {len} bytes"
                    ));
                }
                self.skip(len as usize)
            }
            _ => Err(format!("Invalid IPC Option tag for {field}")),
        }
    }

    fn skip_opt_string_vec(&mut self) -> Result<(), String> {
        match self.read_u8()? {
            0 => Ok(()),
            1 => {
                let count = self.read_u64_le()?;
                if count > MAX_IPC_COMMAND_ARGS as u64 {
                    return Err(format!(
                        "IPC command exceeded max allowed arg count: {count}"
                    ));
                }
                let mut total_bytes = 0usize;
                for _ in 0..count {
                    let arg_len = self.read_u64_le()?;
                    if arg_len > MAX_IPC_COMMAND_ARG_BYTES as u64 {
                        return Err(format!(
                            "IPC command arg exceeded max allowed size: {arg_len} bytes"
                        ));
                    }
                    total_bytes = total_bytes.saturating_add(arg_len as usize);
                    if total_bytes > MAX_IPC_COMMAND_TOTAL_BYTES {
                        return Err(format!(
                            "IPC command exceeded max total size: {total_bytes} bytes"
                        ));
                    }
                    self.skip(arg_len as usize)?;
                }
                Ok(())
            }
            _ => Err("Invalid IPC Option tag for command".to_string()),
        }
    }

    fn skip_opt_bool(&mut self) -> Result<(), String> {
        match self.read_u8()? {
            0 => Ok(()),
            1 => match self.read_u8()? {
                0 | 1 => Ok(()),
                _ => Err("Invalid IPC bool value for hold".to_string()),
            },
            _ => Err("Invalid IPC Option tag for hold".to_string()),
        }
    }
}

/// Validates bincode-encoded `IpcMessage` structure and explicit per-field bounds
/// before calling `bincode::deserialize`, preventing allocation amplification (e.g.,
/// large `Vec<String>` of empty strings) inside a small frame cap.
fn prevalidate_ipc_payload(payload: &[u8]) -> Result<(), String> {
    validate_payload_len(payload.len())?;
    let mut cursor = WireCursor::new(payload);
    match cursor.read_u32_le()? {
        0 | 1 => {
            cursor.skip_opt_string(MAX_IPC_WORKING_DIR_BYTES, "working_directory")?;
            cursor.skip_opt_string_vec()?;
            cursor.skip_opt_string(MAX_IPC_TITLE_BYTES, "title")?;
            cursor.skip_opt_bool()?;
        }
        2 => {} // Ping
        other => return Err(format!("Unknown IPC message variant: {other}")),
    }
    if cursor.pos != payload.len() {
        return Err("Unexpected trailing bytes in IPC payload".to_string());
    }
    Ok(())
}

fn encode_response(response: &IpcResponse) -> Result<Vec<u8>, String> {
    let resp_payload = bincode::serialize(response).map_err(|e| e.to_string())?;
    validate_response_len(resp_payload.len())?;
    let resp_len = resp_payload.len() as u32;
    let mut frame = Vec::with_capacity(4 + resp_payload.len());
    frame.extend_from_slice(&resp_len.to_be_bytes());
    frame.extend_from_slice(&resp_payload);
    Ok(frame)
}

fn dispatch_ipc_payload(payload: &[u8], proxy: &EventLoopProxy) -> Result<Vec<u8>, String> {
    prevalidate_ipc_payload(payload)?;
    let msg: IpcMessage = bincode::deserialize(payload).map_err(|e| e.to_string())?;
    validate_ipc_message(&msg)?;

    let response = match msg {
        IpcMessage::Ping => IpcResponse::Ok,
        IpcMessage::CreateWindow {
            working_directory,
            command,
            title,
            hold,
        } => {
            let event = CustomEvent::IpcCreateWindow {
                working_directory,
                command,
                title,
                hold,
            };
            match proxy.try_send(event) {
                Ok(()) => IpcResponse::Ok,
                Err(TrySendEventError::Full(_)) => {
                    IpcResponse::Error("Server busy: too many pending IPC requests".to_string())
                }
                Err(TrySendEventError::Disconnected(_)) => {
                    IpcResponse::Error("Event loop shut down".to_string())
                }
            }
        }
        IpcMessage::CreateTab {
            working_directory,
            command,
            title,
            hold,
        } => {
            let event = CustomEvent::IpcCreateTab {
                working_directory,
                command,
                title,
                hold,
            };
            match proxy.try_send(event) {
                Ok(()) => IpcResponse::Ok,
                Err(TrySendEventError::Full(_)) => {
                    IpcResponse::Error("Server busy: too many pending IPC requests".to_string())
                }
                Err(TrySendEventError::Disconnected(_)) => {
                    IpcResponse::Error("Event loop shut down".to_string())
                }
            }
        }
    };

    encode_response(&response)
}

#[cfg(test)]
fn handle_client_stream(stream: &mut UnixStream, proxy: &EventLoopProxy) -> Result<(), String> {
    stream
        .set_read_timeout(Some(IPC_CLIENT_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IPC_CLIENT_TIMEOUT))
        .map_err(|e| e.to_string())?;

    let mut len_bytes = [0u8; 4];
    stream
        .read_exact(&mut len_bytes)
        .map_err(|e| e.to_string())?;
    let payload_len = u32::from_be_bytes(len_bytes) as usize;
    validate_payload_len(payload_len)?;

    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload).map_err(|e| e.to_string())?;

    let frame = dispatch_ipc_payload(&payload, proxy)?;
    stream.write_all(&frame).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipc_message_serialization() {
        let msg = IpcMessage::CreateWindow {
            working_directory: Some("/tmp".to_string()),
            command: Some(vec!["echo".to_string(), "hello".to_string()]),
            title: Some("My Custom Window".to_string()),
            hold: Some(true),
        };
        let bytes = bincode::serialize(&msg).expect("Serialize");
        let decoded: IpcMessage = bincode::deserialize(&bytes).expect("Deserialize");

        match decoded {
            IpcMessage::CreateWindow {
                working_directory,
                command,
                title,
                hold,
            } => {
                assert_eq!(working_directory, Some("/tmp".to_string()));
                assert_eq!(command, Some(vec!["echo".to_string(), "hello".to_string()]));
                assert_eq!(title, Some("My Custom Window".to_string()));
                assert_eq!(hold, Some(true));
            }
            _ => panic!("Expected CreateWindow variant"),
        }
    }

    #[test]
    fn test_ipc_zero_length_payload_rejection() {
        let (mut client, mut server) = UnixStream::pair().expect("UnixStream pair");
        // Write 4 zero bytes (payload_len = 0)
        client.write_all(&0u32.to_be_bytes()).unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let res = handle_client_stream(&mut server, &proxy);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("cannot be zero"));
    }

    #[test]
    fn test_ipc_u32_max_and_oversized_payload_rejection() {
        let cases = [
            u32::MAX,
            (MAX_IPC_PAYLOAD_SIZE + 1) as u32,
            (MAX_IPC_PAYLOAD_SIZE * 2) as u32,
        ];
        for &oversized in &cases {
            let (mut client, mut server) = UnixStream::pair().expect("UnixStream pair");
            client.write_all(&oversized.to_be_bytes()).unwrap();

            let (tx, _rx) = std::sync::mpsc::channel();
            let proxy = EventLoopProxy::new(tx, -1);
            let res = handle_client_stream(&mut server, &proxy);
            assert!(
                res.is_err(),
                "Expected error for oversized len {}",
                oversized
            );
            assert!(
                res.unwrap_err().contains("exceeded max allowed size"),
                "Expected size limit error message"
            );
        }
    }

    #[test]
    fn test_ipc_truncated_header_and_body_handling() {
        // Truncated headers: 1, 2, or 3 bytes written then socket closed
        for partial_len in 1..4 {
            let (mut client, mut server) = UnixStream::pair().expect("UnixStream pair");
            let partial_bytes = [0u8; 3];
            client.write_all(&partial_bytes[..partial_len]).unwrap();
            drop(client); // Close writing side prematurely

            let (tx, _rx) = std::sync::mpsc::channel();
            let proxy = EventLoopProxy::new(tx, -1);
            let res = handle_client_stream(&mut server, &proxy);
            assert!(res.is_err());
        }

        // Truncated body: declares 500 bytes, sends only 10 bytes then closes
        {
            let (mut client, mut server) = UnixStream::pair().expect("UnixStream pair");
            let declared_len = 500u32;
            client.write_all(&declared_len.to_be_bytes()).unwrap();
            client.write_all(&[42u8; 10]).unwrap();
            drop(client);

            let (tx, _rx) = std::sync::mpsc::channel();
            let proxy = EventLoopProxy::new(tx, -1);
            let res = handle_client_stream(&mut server, &proxy);
            assert!(res.is_err());
        }
    }

    #[test]
    fn test_ipc_corrupted_bincode_payload_rejection() {
        let (mut client, mut server) = UnixStream::pair().expect("UnixStream pair");
        let garbage = vec![0xDE, 0xAD, 0xBE, 0xEF, 0xFF, 0x00, 0xAA, 0x55];
        let len = garbage.len() as u32;
        client.write_all(&len.to_be_bytes()).unwrap();
        client.write_all(&garbage).unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let res = handle_client_stream(&mut server, &proxy);
        assert!(res.is_err());
    }

    #[test]
    fn test_ipc_stale_socket_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("stale.sock");

        // Bind and drop listener without unlinking to create a stale socket (ECONNREFUSED)
        {
            let _listener = UnixListener::bind(&sock_path).unwrap();
        }
        assert!(sock_path.exists());

        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let mut handle = start_ipc_server_at(proxy, sock_path.clone())
            .expect("stale socket must be positively identified and recovered");

        let resp = send_ipc_message_to(&sock_path, &IpcMessage::Ping).unwrap();
        assert!(matches!(resp, IpcResponse::Ok));
        handle.shutdown();
    }

    #[test]
    fn test_ipc_ambiguous_or_non_socket_not_unlinked() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Hung/unresponsive socket (accepts connection, never responds to Ping)
        let hung_path = dir.path().join("hung.sock");
        let hung_listener = UnixListener::bind(&hung_path).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            if let Ok((stream, _)) = hung_listener.accept() {
                let _ = done_rx.recv_timeout(Duration::from_secs(2));
                drop(stream);
            }
        });

        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let res = start_ipc_server_at(proxy.clone(), hung_path.clone());
        assert!(res.is_err(), "hung/ambiguous socket must not be replaced");
        assert!(
            hung_path.exists(),
            "hung/ambiguous socket must NOT be unlinked"
        );
        let _ = done_tx.send(());
        let _ = server_thread.join();

        // 2. Non-socket regular file must never be unlinked
        let regular_path = dir.path().join("regular.sock");
        fs::write(&regular_path, b"do-not-delete").unwrap();
        let res = start_ipc_server_at(proxy, regular_path.clone());
        assert!(res.is_err());
        assert_eq!(fs::read(&regular_path).unwrap(), b"do-not-delete");
    }

    #[test]
    fn test_ipc_returns_busy_error_when_bounded_queue_full() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("full.sock");
        let queue = crate::app::app::BoundedEventQueue::new();
        let proxy = EventLoopProxy::new_bounded(queue.clone(), None);
        let mut handle = start_ipc_server_at(proxy, sock_path.clone()).unwrap();

        for i in 0..crate::app::app::MAX_CHANNEL_IPC_EVENTS {
            let resp = send_ipc_message_to(
                &sock_path,
                &IpcMessage::CreateTab {
                    working_directory: None,
                    command: None,
                    title: Some(format!("tab-{i}")),
                    hold: None,
                },
            )
            .expect("send within cap");
            assert!(matches!(resp, IpcResponse::Ok));
        }

        // Next request must immediately return Server busy error
        let overflow_resp = send_ipc_message_to(
            &sock_path,
            &IpcMessage::CreateWindow {
                working_directory: None,
                command: None,
                title: Some("overflow".to_string()),
                hold: None,
            },
        )
        .expect("overflow request must receive error response");
        match overflow_resp {
            IpcResponse::Error(msg) => assert!(
                msg.contains("Server busy"),
                "Expected busy error, got: {msg}"
            ),
            IpcResponse::Ok => panic!("Expected Server busy error when IPC queue is full"),
        }

        // Ping must remain responsive even when IPC queue is full
        let ping_resp = send_ipc_message_to(&sock_path, &IpcMessage::Ping).expect("ping");
        assert!(matches!(ping_resp, IpcResponse::Ok));

        handle.shutdown();
    }

    #[test]
    fn test_ipc_healthy_but_busy_server_with_slow_clients() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("busy.sock");
        let (tx, rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let mut handle = start_ipc_server_at(proxy.clone(), sock_path.clone()).unwrap();

        // Connect multiple slow clients that hold connections open with 0 bytes or partial headers
        let mut slow_clients = Vec::new();
        for i in 0..8 {
            let mut stream = UnixStream::connect(&sock_path).unwrap();
            if i % 2 == 0 {
                stream.write_all(&[0x00, 0x01]).unwrap();
            }
            slow_clients.push(stream);
        }

        // Ping must respond promptly without being starved by slow clients
        let t0 = Instant::now();
        let ping_resp = send_ipc_message_to_with_timeout(
            &sock_path,
            &IpcMessage::Ping,
            Duration::from_millis(100),
        )
        .expect("Ping must succeed despite slow connected clients");
        assert!(matches!(ping_resp, IpcResponse::Ok));
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "Ping took too long under slow-client load: {:?}",
            t0.elapsed()
        );

        // Normal CreateWindow request must also succeed promptly
        let win_resp = send_ipc_message_to_with_timeout(
            &sock_path,
            &IpcMessage::CreateWindow {
                working_directory: Some("/tmp".to_string()),
                command: None,
                title: Some("FastWindow".to_string()),
                hold: Some(false),
            },
            Duration::from_millis(100),
        )
        .expect("CreateWindow must succeed despite slow connected clients");
        assert!(matches!(win_resp, IpcResponse::Ok));
        let ev = rx
            .recv_timeout(Duration::from_millis(100))
            .expect("Expected IpcCreateWindow event");
        assert!(matches!(ev, CustomEvent::IpcCreateWindow { .. }));

        // Concurrent/duplicate startup must detect the live busy server and NOT unlink its socket
        let dup = start_ipc_server_at(proxy, sock_path.clone());
        assert!(dup.is_err());
        assert!(sock_path.exists());
        assert!(matches!(
            send_ipc_message_to(&sock_path, &IpcMessage::Ping),
            Ok(IpcResponse::Ok)
        ));

        // Shutdown must still be prompt even while slow clients remain connected
        let shutdown_t0 = Instant::now();
        handle.shutdown();
        assert!(shutdown_t0.elapsed() < Duration::from_millis(200));
        drop(slow_clients);
    }

    #[test]
    fn test_ipc_concurrent_startup_serializes_single_instance() {
        for start_with_stale in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let sock_path = dir.path().join("concurrent.sock");
            if start_with_stale {
                let _stale = UnixListener::bind(&sock_path).unwrap();
            }

            let num_launchers = 8usize;
            let barrier = Arc::new(std::sync::Barrier::new(num_launchers));
            let mut threads = Vec::with_capacity(num_launchers);

            for _ in 0..num_launchers {
                let bar = Arc::clone(&barrier);
                let sp = sock_path.clone();
                threads.push(thread::spawn(move || {
                    let (tx, _rx) = std::sync::mpsc::channel();
                    let proxy = EventLoopProxy::new(tx, -1);
                    bar.wait();
                    start_ipc_server_at(proxy, sp)
                }));
            }

            let mut winners = Vec::new();
            let mut failures = 0usize;
            for t in threads {
                match t.join().unwrap() {
                    Ok(handle) => winners.push(handle),
                    Err(_) => failures += 1,
                }
            }

            assert_eq!(
                winners.len(),
                1,
                "Expected exactly 1 winning IPC server (start_with_stale={})",
                start_with_stale
            );
            assert_eq!(failures, num_launchers - 1);
            assert!(sock_path.exists());

            let resp = send_ipc_message_to(&sock_path, &IpcMessage::Ping)
                .expect("Winning IPC server must remain alive and responsive");
            assert!(matches!(resp, IpcResponse::Ok));

            for mut h in winners {
                h.shutdown();
            }
        }
    }

    #[test]
    fn test_ipc_partial_large_header_does_not_eagerly_allocate() {
        let (s1, _s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);

        let mut conn = ClientConn::new(s1, Instant::now());
        let mut budget = IpcByteBudget::default();
        // Simulate receiving a 4-byte header claiming MAX_IPC_PAYLOAD_SIZE payload
        let hdr = (MAX_IPC_PAYLOAD_SIZE as u32).to_be_bytes();
        // Feed via _s2
        let mut writer = _s2;
        writer.write_all(&hdr).unwrap();

        assert!(conn.drive(&proxy, &mut budget));
        match &conn.state {
            ClientState::ReadingBody { buf, expected_len } => {
                assert_eq!(*expected_len, MAX_IPC_PAYLOAD_SIZE);
                assert!(buf.capacity() <= 4096, "must not eagerly allocate payload");
            }
            _ => panic!("expected ReadingBody state"),
        }
        assert_eq!(budget.total(), 0, "header alone must not consume body budget");
    }

    #[test]
    fn test_ipc_prevalidator_matches_bincode_for_all_variants() {
        let cases = vec![
            IpcMessage::Ping,
            IpcMessage::CreateWindow {
                working_directory: None,
                command: None,
                title: None,
                hold: None,
            },
            IpcMessage::CreateWindow {
                working_directory: Some("/tmp/project".to_string()),
                command: Some(vec!["bash".to_string(), "-lc".to_string(), "echo hi".to_string()]),
                title: Some("Title".to_string()),
                hold: Some(true),
            },
            IpcMessage::CreateTab {
                working_directory: Some("/".to_string()),
                command: Some(Vec::new()),
                title: None,
                hold: Some(false),
            },
        ];

        for msg in cases {
            validate_ipc_message(&msg).expect("valid message");
            let bytes = bincode::serialize(&msg).expect("serialize");
            prevalidate_ipc_payload(&bytes).expect("prevalidate must accept valid bincode");
        }
    }

    #[test]
    fn test_ipc_field_bounds_validation_and_empty_string_bomb_rejection() {
        // Oversized working_directory
        let bad_wd = IpcMessage::CreateWindow {
            working_directory: Some("a".repeat(MAX_IPC_WORKING_DIR_BYTES + 1)),
            command: None,
            title: None,
            hold: None,
        };
        assert!(validate_ipc_message(&bad_wd).is_err());
        let bad_wd_bytes = bincode::serialize(&bad_wd).unwrap();
        assert!(prevalidate_ipc_payload(&bad_wd_bytes).is_err());

        // Oversized title
        let bad_title = IpcMessage::CreateTab {
            working_directory: None,
            command: None,
            title: Some("t".repeat(MAX_IPC_TITLE_BYTES + 1)),
            hold: None,
        };
        assert!(validate_ipc_message(&bad_title).is_err());
        let bad_title_bytes = bincode::serialize(&bad_title).unwrap();
        assert!(prevalidate_ipc_payload(&bad_title_bytes).is_err());

        // Too many empty-string command args fitting inside MAX_IPC_PAYLOAD_SIZE (empty-string bomb)
        let bomb = IpcMessage::CreateWindow {
            working_directory: None,
            command: Some(vec![String::new(); MAX_IPC_COMMAND_ARGS + 1]),
            title: None,
            hold: None,
        };
        let bomb_bytes = bincode::serialize(&bomb).unwrap();
        assert!(bomb_bytes.len() < MAX_IPC_PAYLOAD_SIZE);
        assert!(prevalidate_ipc_payload(&bomb_bytes).is_err());
        assert!(validate_ipc_message(&bomb).is_err());

        // Single oversized command arg
        let bad_arg = IpcMessage::CreateWindow {
            working_directory: None,
            command: Some(vec!["x".repeat(MAX_IPC_COMMAND_ARG_BYTES + 1)]),
            title: None,
            hold: None,
        };
        assert!(validate_ipc_message(&bad_arg).is_err());
        let bad_arg_bytes = bincode::serialize(&bad_arg).unwrap();
        assert!(prevalidate_ipc_payload(&bad_arg_bytes).is_err());

        // Total command bytes exceeded across valid-sized args
        let args_count = (MAX_IPC_COMMAND_TOTAL_BYTES / MAX_IPC_COMMAND_ARG_BYTES) + 1;
        let bad_total = IpcMessage::CreateWindow {
            working_directory: None,
            command: Some(vec!["c".repeat(MAX_IPC_COMMAND_ARG_BYTES); args_count]),
            title: None,
            hold: None,
        };
        assert!(validate_ipc_message(&bad_total).is_err());
        let bad_total_bytes = bincode::serialize(&bad_total).unwrap();
        assert!(prevalidate_ipc_payload(&bad_total_bytes).is_err());

        // Trailing bytes rejected
        let mut trailing = bincode::serialize(&IpcMessage::Ping).unwrap();
        trailing.push(0x42);
        assert!(prevalidate_ipc_payload(&trailing).is_err());

        // Invalid option tag rejected
        let mut bad_tag = bincode::serialize(&IpcMessage::CreateWindow {
            working_directory: None,
            command: None,
            title: None,
            hold: None,
        })
        .unwrap();
        bad_tag[4] = 2;
        assert!(prevalidate_ipc_payload(&bad_tag).is_err());
    }

    #[test]
    fn test_ipc_server_wide_inflight_budget_caps_concurrent_bodies() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::new(tx, -1);
        let mut budget = IpcByteBudget::default();

        let body_len = MAX_IPC_PAYLOAD_SIZE;
        let fill_count = MAX_IPC_INFLIGHT_BYTES / body_len;
        let mut conns = Vec::new();
        let mut writers = Vec::new();

        // Fill general budget completely with partial bodies (leave 1 byte unsent)
        for _ in 0..fill_count {
            let (s1, mut s2) = UnixStream::pair().unwrap();
            s1.set_nonblocking(true).unwrap();
            s2.write_all(&(body_len as u32).to_be_bytes()).unwrap();
            // Write body in chunks up to body_len - 1
            let partial = vec![b'A'; body_len - 1];
            s2.write_all(&partial).unwrap();
            let mut conn = ClientConn::new(s1, Instant::now());
            assert!(conn.drive(&proxy, &mut budget));
            conns.push(conn);
            writers.push(s2);
        }
        assert!(budget.general_bytes <= MAX_IPC_INFLIGHT_BYTES);

        // One more general-lane client with body_len bytes must hit the budget ceiling
        let (os1, mut os2) = UnixStream::pair().unwrap();
        os1.set_nonblocking(true).unwrap();
        os2.write_all(&(body_len as u32).to_be_bytes()).unwrap();
        os2.write_all(&vec![b'B'; 4096]).unwrap();
        let mut overflow = ClientConn::new(os1, Instant::now());
        let _ = overflow.drive(&proxy, &mut budget);
        assert!(
            budget.general_bytes <= MAX_IPC_INFLIGHT_BYTES,
            "aggregate general bytes exceeded MAX_IPC_INFLIGHT_BYTES"
        );

        // Overflow client must be rejected with Server busy (either directly or after last avail bytes)
        let mut saw_busy = false;
        if let ClientState::Writing { ref buf, .. } = overflow.state {
            let resp: IpcResponse = bincode::deserialize(&buf[4..]).unwrap();
            saw_busy = matches!(resp, IpcResponse::Error(ref msg) if msg.contains("Server busy"));
        } else {
            // Drain the tiny remaining gap so budget.available(false) == 0
            os2.write_all(&vec![b'B'; 4096]).unwrap();
            let _ = overflow.drive(&proxy, &mut budget);
            if let ClientState::Writing { ref buf, .. } = overflow.state {
                let resp: IpcResponse = bincode::deserialize(&buf[4..]).unwrap();
                saw_busy =
                    matches!(resp, IpcResponse::Error(ref msg) if msg.contains("Server busy"));
            }
        }
        assert!(saw_busy, "Expected Server busy response on budget exhaustion");
        overflow.release_accounting(&mut budget);

        // Fast-lane Ping must still succeed even while general budget is completely saturated
        let (ps1, mut ps2) = UnixStream::pair().unwrap();
        ps1.set_nonblocking(true).unwrap();
        let ping_bytes = bincode::serialize(&IpcMessage::Ping).unwrap();
        ps2.write_all(&(ping_bytes.len() as u32).to_be_bytes())
            .unwrap();
        ps2.write_all(&ping_bytes).unwrap();
        let mut ping_conn = ClientConn::new(ps1, Instant::now());
        let _ = ping_conn.drive(&proxy, &mut budget);
        ping_conn.release_accounting(&mut budget);

        let mut resp_hdr = [0u8; 4];
        ps2.read_exact(&mut resp_hdr).unwrap();
        let resp_len = u32::from_be_bytes(resp_hdr) as usize;
        let mut resp_buf = vec![0u8; resp_len];
        ps2.read_exact(&mut resp_buf).unwrap();
        let resp: IpcResponse = bincode::deserialize(&resp_buf).unwrap();
        assert!(matches!(resp, IpcResponse::Ok));

        // Releasing all connections returns budget to 0
        for mut c in conns {
            c.release_accounting(&mut budget);
        }
        assert_eq!(budget.total(), 0);
    }

    #[test]
    fn test_ipc_client_rejects_oversized_request_and_response() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let oversized = IpcMessage::CreateWindow {
            working_directory: Some("x".repeat(MAX_IPC_WORKING_DIR_BYTES + 1)),
            command: None,
            title: None,
            hold: None,
        };
        let err = send_ipc_message_on_stream(&mut client, &oversized, Duration::from_millis(100))
            .unwrap_err();
        assert!(err.contains("working_directory"));

        // Oversized response header rejected
        let (mut client, mut server) = UnixStream::pair().unwrap();
        server
            .write_all(&((MAX_IPC_RESPONSE_SIZE + 1) as u32).to_be_bytes())
            .unwrap();
        let err =
            send_ipc_message_on_stream(&mut client, &IpcMessage::Ping, Duration::from_millis(100))
                .unwrap_err();
        assert!(err.contains("exceeded max allowed size"));
    }
}
