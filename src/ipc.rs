use crate::app::app::{CustomEvent, EventLoopProxy};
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

pub const MAX_IPC_PAYLOAD_SIZE: usize = 16 * 1024 * 1024;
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
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;

    let payload = bincode::serialize(msg).map_err(|e| e.to_string())?;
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
    if resp_len == 0 {
        return Err("IPC response length cannot be zero".to_string());
    }
    if resp_len > MAX_IPC_PAYLOAD_SIZE {
        return Err(format!(
            "IPC response exceeded max allowed size: {} bytes",
            resp_len
        ));
    }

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

enum ClientState {
    ReadingHeader { buf: [u8; 4], pos: usize },
    ReadingBody { buf: Vec<u8>, expected_len: usize },
    Writing { buf: Vec<u8>, pos: usize },
}

struct ClientConn {
    stream: UnixStream,
    deadline: Instant,
    state: ClientState,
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
        }
    }

    fn poll_events(&self) -> libc::c_short {
        match self.state {
            ClientState::ReadingHeader { .. } | ClientState::ReadingBody { .. } => libc::POLLIN,
            ClientState::Writing { .. } => libc::POLLOUT,
        }
    }

    /// Drives the connection state machine non-blockingly. Returns `true` if the connection
    /// should remain open and `false` if finished, errored, or closed by peer.
    fn drive(&mut self, proxy: &EventLoopProxy) -> bool {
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
                        match dispatch_ipc_payload(buf, proxy) {
                            Ok(resp_frame) => {
                                self.state = ClientState::Writing {
                                    buf: resp_frame,
                                    pos: 0,
                                };
                            }
                            Err(_) => return false,
                        }
                        continue;
                    }
                    let mut tmp = [0u8; 8192];
                    let to_read = remaining.min(tmp.len());
                    match self.stream.read(&mut tmp[..to_read]) {
                        Ok(0) => return false,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.len() == *expected_len {
                                match dispatch_ipc_payload(buf, proxy) {
                                    Ok(resp_frame) => {
                                        self.state = ClientState::Writing {
                                            buf: resp_frame,
                                            pos: 0,
                                        };
                                    }
                                    Err(_) => return false,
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

    while running.load(Ordering::SeqCst) {
        let now = Instant::now();
        clients.retain(|c| now < c.deadline);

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

        // Drive existing clients first so completed ones free slots immediately.
        let mut idx = 0usize;
        while idx < clients.len() {
            let revents = pollfds[client_pfd_start + idx].revents;
            let keep = if (revents & (libc::POLLIN | libc::POLLOUT)) != 0 {
                clients[idx].drive(&proxy)
            } else {
                (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) == 0
            };
            if keep {
                idx += 1;
            } else {
                clients.swap_remove(idx);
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
                        if conn.drive(&proxy) {
                            clients.push(conn);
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

fn dispatch_ipc_payload(payload: &[u8], proxy: &EventLoopProxy) -> Result<Vec<u8>, String> {
    let msg: IpcMessage = bincode::deserialize(payload).map_err(|e| e.to_string())?;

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
            if proxy.send(event).is_ok() {
                IpcResponse::Ok
            } else {
                IpcResponse::Error("Event loop shut down".to_string())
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
            if proxy.send(event).is_ok() {
                IpcResponse::Ok
            } else {
                IpcResponse::Error("Event loop shut down".to_string())
            }
        }
    };

    let resp_payload = bincode::serialize(&response).map_err(|e| e.to_string())?;
    let resp_len = resp_payload.len() as u32;
    let mut frame = Vec::with_capacity(4 + resp_payload.len());
    frame.extend_from_slice(&resp_len.to_be_bytes());
    frame.extend_from_slice(&resp_payload);
    Ok(frame)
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
        // Simulate receiving a 4-byte header claiming 16 MiB payload
        let hdr = (MAX_IPC_PAYLOAD_SIZE as u32).to_be_bytes();
        // Feed via _s2
        let mut writer = _s2;
        writer.write_all(&hdr).unwrap();

        assert!(conn.drive(&proxy));
        match &conn.state {
            ClientState::ReadingBody { buf, expected_len } => {
                assert_eq!(*expected_len, MAX_IPC_PAYLOAD_SIZE);
                assert!(buf.capacity() <= 4096, "must not eagerly allocate 16 MiB");
            }
            _ => panic!("expected ReadingBody state"),
        }
    }
}
