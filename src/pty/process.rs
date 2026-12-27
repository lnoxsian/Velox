use crate::pty::master::PtyMaster;
use nix::pty::{Winsize, openpty};
use std::ffi::CString;
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub enum PtyError {
    Fork(String),
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PtyError::Fork(msg) => write!(f, "PTY fork error: {}", msg),
        }
    }
}

impl std::error::Error for PtyError {}

/// Terminal identification string indicating 256-color xterm emulation.
pub const VELOX_TERM: &str = "xterm-256color";

/// Color terminal capability string indicating 24-bit direct color (truecolor) support.
pub const VELOX_COLORTERM: &str = "truecolor";

/// Configures terminal-specific environment variables for a child process.
///
/// # Environment Policy
/// - **Preserve Inherited Environment**: Velox inherits the parent process environment
///   by default. It never calls `env_clear()`, ensuring that user and system configuration
///   remain available to child processes.
/// - **Terminal-Specific Variables**: Velox explicitly sets only `TERM` (`xterm-256color`) and
///   `COLORTERM` (`truecolor`) in one central location to describe its terminal capability profile.
/// - **Inherited System Variables**: Essential system environment variables such as `PATH`,
///   `HOME`, `USER`, `LOGNAME`, `SHELL`, locale variables (`LANG`, `LANGUAGE`, `LC_ALL`, `LC_CTYPE`),
///   proxy configurations (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`), session/desktop variables
///   (`XDG_CONFIG_DIRS`, `XDG_DATA_DIRS`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY`,
///   `WAYLAND_DISPLAY`), and authentication sockets (`SSH_AUTH_SOCK`) remain inherited and are
///   never cleared, overwritten, or substituted with empty fallbacks.
/// - **No VTE/Terminator Specifics**: Terminator and VTE-specific environment variables
///   (`VTE_VERSION`, `TERMINATOR_DBUS_NAME`, `TERMINATOR_DBUS_PATH`, `TERMINATOR_UUID`)
///   are not copied, set, or required.
/// - **Terminfo Preserved**: `TERMINFO` and `TERMINFO_DIRS` are intentionally preserved as inherited
///   and not overridden because Velox targets standard `xterm-256color`.
/// - **Package Manager Neutrality**: `DEBIAN_FRONTEND` is not set by Velox; package-manager
///   behavior is not modified.
pub fn configure_terminal_environment(command: &mut std::process::Command) {
    command.env("TERM", VELOX_TERM);
    command.env("COLORTERM", VELOX_COLORTERM);
}

/// Immutable, fork-safe environment snapshot for `libc::execve`.
///
/// `env_cstrings` is never mutated after construction, so each `CString`'s heap buffer
/// address remains stable for the lifetime of the `Arc<TerminalEnvSnapshot>`, and
/// `envp_ptrs` holds pointers strictly into `env_cstrings` plus a trailing null terminator.
pub struct TerminalEnvSnapshot {
    env_cstrings: Vec<CString>,
    envp_ptrs: Vec<*const libc::c_char>,
    epoch: u64,
}

// SAFETY: `env_cstrings` is immutable after construction and `envp_ptrs` only references
// heap buffers owned by `env_cstrings` (plus a trailing null pointer).
unsafe impl Send for TerminalEnvSnapshot {}
unsafe impl Sync for TerminalEnvSnapshot {}

impl TerminalEnvSnapshot {
    #[inline]
    pub fn envp_ptr(&self) -> *const *const libc::c_char {
        self.envp_ptrs.as_ptr()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.env_cstrings.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.env_cstrings.is_empty()
    }

    pub fn cstrings(&self) -> &[CString] {
        &self.env_cstrings
    }

    pub fn envp_ptrs(&self) -> &[*const libc::c_char] {
        &self.envp_ptrs
    }
}

static TERMINAL_ENV_EPOCH: AtomicU64 = AtomicU64::new(0);
static TERMINAL_ENV_SNAPSHOT: Mutex<Option<Arc<TerminalEnvSnapshot>>> = Mutex::new(None);

fn build_env_cstrings_no_map() -> (Vec<CString>, Vec<*const libc::c_char>) {
    use std::os::unix::ffi::OsStrExt;
    let mut env_cstrings: Vec<CString> = Vec::new();
    let mut scratch = Vec::with_capacity(256);

    for (k, v) in std::env::vars_os() {
        let kb = k.as_bytes();
        if kb == b"TERM" || kb == b"COLORTERM" {
            continue;
        }
        scratch.clear();
        scratch.reserve(kb.len() + 1 + v.as_bytes().len());
        scratch.extend_from_slice(kb);
        scratch.push(b'=');
        scratch.extend_from_slice(v.as_bytes());
        if let Ok(cs) = CString::new(scratch.as_slice()) {
            env_cstrings.push(cs);
        }
    }

    let term_kv = format!("TERM={VELOX_TERM}");
    let colorterm_kv = format!("COLORTERM={VELOX_COLORTERM}");
    if let Ok(cs) = CString::new(term_kv) {
        env_cstrings.push(cs);
    }
    if let Ok(cs) = CString::new(colorterm_kv) {
        env_cstrings.push(cs);
    }

    let mut envp_ptrs: Vec<*const libc::c_char> = Vec::with_capacity(env_cstrings.len() + 1);
    for cs in &env_cstrings {
        envp_ptrs.push(cs.as_ptr());
    }
    envp_ptrs.push(std::ptr::null());
    (env_cstrings, envp_ptrs)
}

/// Invalidates the cached PTY environment snapshot so the next spawn rebuilds it
/// from the current process environment. Call after mutating env vars at runtime.
pub fn invalidate_terminal_env_cache() {
    TERMINAL_ENV_EPOCH.fetch_add(1, Ordering::Release);
    if let Ok(mut guard) = TERMINAL_ENV_SNAPSHOT.lock() {
        *guard = None;
    }
}

/// Returns a shared immutable environment snapshot for `execve`, building or
/// refreshing it only on first use or after `invalidate_terminal_env_cache()`.
pub fn get_terminal_env_snapshot() -> Arc<TerminalEnvSnapshot> {
    let epoch = TERMINAL_ENV_EPOCH.load(Ordering::Acquire);
    if let Ok(guard) = TERMINAL_ENV_SNAPSHOT.lock()
        && let Some(ref snap) = *guard
        && snap.epoch == epoch
    {
        return Arc::clone(snap);
    }

    // Build outside the lock to minimize contention if two spawns race on refresh.
    let (env_cstrings, envp_ptrs) = build_env_cstrings_no_map();
    let snap = Arc::new(TerminalEnvSnapshot {
        env_cstrings,
        envp_ptrs,
        epoch,
    });

    if let Ok(mut guard) = TERMINAL_ENV_SNAPSHOT.lock() {
        // Only cache if no invalidation raced while we were building.
        if TERMINAL_ENV_EPOCH.load(Ordering::Acquire) == epoch {
            *guard = Some(Arc::clone(&snap));
        }
    }
    snap
}

pub fn build_terminal_env_cstrings() -> (Vec<CString>, Vec<*const libc::c_char>) {
    build_env_cstrings_no_map()
}

pub fn resolve_executable_in_path(program: &str) -> Option<String> {
    let p = std::path::Path::new(program);
    if p.is_absolute() {
        if p.exists() {
            return Some(program.to_string());
        }
        return None;
    }
    if program.contains('/') {
        if p.exists() {
            return Some(program.to_string());
        }
        return None;
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }
    None
}

struct ForkGuard {
    master_fd: std::os::fd::RawFd,
    slave_fd: std::os::fd::RawFd,
    err_read_fd: std::os::fd::RawFd,
    err_write_fd: std::os::fd::RawFd,
    disarmed: bool,
}

impl Drop for ForkGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            unsafe {
                if self.master_fd >= 0 {
                    libc::close(self.master_fd);
                }
                if self.slave_fd >= 0 {
                    libc::close(self.slave_fd);
                }
                if self.err_read_fd >= 0 {
                    libc::close(self.err_read_fd);
                }
                if self.err_write_fd >= 0 {
                    libc::close(self.err_write_fd);
                }
            }
        }
    }
}

pub fn spawn_process(
    shell_path: &str,
    command: Option<&[String]>,
    working_directory: Option<&str>,
) -> Result<PtyMaster, PtyError> {
    spawn_process_with_size(shell_path, command, working_directory, None)
}

pub fn spawn_process_with_size(
    shell_path: &str,
    command: Option<&[String]>,
    working_directory: Option<&str>,
    initial_size: Option<(u16, u16)>,
) -> Result<PtyMaster, PtyError> {
    // 1. Pre-build argument CStrings in parent before fork
    let (prog_cstring, argv_cstrings) = if let Some(args) = command
        && !args.is_empty()
    {
        let prog = resolve_executable_in_path(&args[0]).unwrap_or_else(|| args[0].clone());
        let prog_cs = CString::new(prog.as_bytes()).map_err(|e| PtyError::Fork(e.to_string()))?;
        let mut argv = Vec::with_capacity(args.len());
        for arg in args {
            argv.push(CString::new(arg.as_bytes()).map_err(|e| PtyError::Fork(e.to_string()))?);
        }
        (prog_cs, argv)
    } else {
        let prog = resolve_executable_in_path(shell_path).unwrap_or_else(|| shell_path.to_string());
        let prog_cs = CString::new(prog.as_bytes()).map_err(|e| PtyError::Fork(e.to_string()))?;
        let argv = vec![prog_cs.clone()];
        (prog_cs, argv)
    };
    let mut argv_ptrs: Vec<*const libc::c_char> =
        argv_cstrings.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    // 2. Reuse immutable environment snapshot in parent across fork (no per-spawn HashMap/CString rebuild)
    let env_snapshot = get_terminal_env_snapshot();
    let envp_ptr = env_snapshot.envp_ptr();

    // 3. Pre-resolve working directory in parent
    let c_dir = working_directory
        .filter(|d| std::path::Path::new(d).is_dir())
        .and_then(|d| CString::new(d.as_bytes()).ok());

    // 4. Create PTY with initial geometry if requested
    let pty = if let Some((cols, rows)) = initial_size {
        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        openpty(Some(&ws), None).map_err(|e| PtyError::Fork(e.to_string()))?
    } else {
        openpty(None, None).map_err(|e| PtyError::Fork(e.to_string()))?
    };
    let master_fd = pty.master.into_raw_fd();
    let slave_fd = pty.slave.into_raw_fd();

    // 5. Create O_CLOEXEC sync pipe for synchronous error reporting
    let mut err_pipe = [-1, -1];
    let pipe_res = unsafe { libc::pipe2(err_pipe.as_mut_ptr(), libc::O_CLOEXEC) };
    if pipe_res != 0 {
        unsafe {
            libc::close(master_fd);
            libc::close(slave_fd);
        }
        return Err(PtyError::Fork(std::io::Error::last_os_error().to_string()));
    }
    let err_read_fd = err_pipe[0];
    let err_write_fd = err_pipe[1];

    let mut guard = ForkGuard {
        master_fd,
        slave_fd,
        err_read_fd,
        err_write_fd,
        disarmed: false,
    };

    let fork_result = unsafe { nix::unistd::fork() };
    match fork_result {
        Ok(nix::unistd::ForkResult::Child) => {
            guard.disarmed = true;
            unsafe {
                libc::close(err_read_fd);
                libc::close(master_fd);

                // Relocate err_write_fd above 0..=2 before dup2 overwrites stdio descriptors.
                let mut err_write_fd = err_write_fd;
                if err_write_fd <= 2 {
                    let relocated = libc::fcntl(err_write_fd, libc::F_DUPFD_CLOEXEC, 3);
                    if relocated < 0 {
                        let err = libc::__errno_location().read();
                        let _ =
                            libc::write(err_write_fd, &err as *const _ as *const libc::c_void, 4);
                        libc::_exit(127);
                    }
                    libc::close(err_write_fd);
                    err_write_fd = relocated;
                }

                if libc::setsid() < 0 {
                    let err = libc::__errno_location().read();
                    let _ = libc::write(err_write_fd, &err as *const _ as *const libc::c_void, 4);
                    libc::_exit(127);
                }
                #[cfg(target_os = "linux")]
                libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);

                let pid = libc::getpid();
                libc::tcsetpgrp(slave_fd, pid);

                if libc::dup2(slave_fd, libc::STDIN_FILENO) < 0
                    || libc::dup2(slave_fd, libc::STDOUT_FILENO) < 0
                    || libc::dup2(slave_fd, libc::STDERR_FILENO) < 0
                {
                    let err = libc::__errno_location().read();
                    let _ = libc::write(err_write_fd, &err as *const _ as *const libc::c_void, 4);
                    libc::_exit(127);
                }

                if slave_fd > 2 {
                    libc::close(slave_fd);
                }

                // Reset standard Unix signal dispositions to default
                for &sig in &[
                    libc::SIGPIPE,
                    libc::SIGCHLD,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGHUP,
                    libc::SIGTSTP,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                let mut empty_mask: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut empty_mask);
                libc::sigprocmask(libc::SIG_SETMASK, &empty_mask, std::ptr::null_mut());

                if let Some(ref dir) = c_dir {
                    let _ = libc::chdir(dir.as_ptr());
                }

                // Preserve err_write_fd on descriptor 3 with FD_CLOEXEC
                if err_write_fd != 3 {
                    libc::dup2(err_write_fd, 3);
                    libc::close(err_write_fd);
                }
                let f_flags = libc::fcntl(3, libc::F_GETFD, 0);
                if f_flags >= 0 {
                    libc::fcntl(3, libc::F_SETFD, f_flags | libc::FD_CLOEXEC);
                }

                // Close all inherited file descriptors >= 4
                #[cfg(target_os = "linux")]
                {
                    if libc::syscall(libc::SYS_close_range, 4, libc::c_uint::MAX, 0) != 0 {
                        let max_fd =
                            libc::sysconf(libc::_SC_OPEN_MAX).clamp(256, 4096) as libc::c_int;
                        for fd in 4..max_fd {
                            libc::close(fd);
                        }
                    }
                }

                libc::execve(
                    prog_cstring.as_ptr(),
                    argv_ptrs.as_ptr(),
                    envp_ptr,
                );

                // If execve returned, write exact errno to sync pipe and exit
                let err = libc::__errno_location().read();
                let _ = libc::write(3, &err as *const _ as *const libc::c_void, 4);
                libc::_exit(127);
            }
        }
        Ok(nix::unistd::ForkResult::Parent { child }) => {
            unsafe {
                libc::close(err_write_fd);
            }
            guard.err_write_fd = -1;

            let ret = unsafe { libc::close(slave_fd) };
            guard.slave_fd = -1;
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    log::warn!("Failed to close slave_fd {} in parent: {}", slave_fd, err);
                }
            }

            // Check if child reported an exec error synchronously (retrying EINTR and short reads)
            let mut err_buf = [0u8; 4];
            let mut err_read_total = 0usize;
            while err_read_total < err_buf.len() {
                let r = unsafe {
                    libc::read(
                        err_read_fd,
                        err_buf[err_read_total..].as_mut_ptr() as *mut libc::c_void,
                        err_buf.len() - err_read_total,
                    )
                };
                if r > 0 {
                    err_read_total += r as usize;
                } else if r == 0 {
                    break;
                } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            unsafe {
                libc::close(err_read_fd);
            }
            guard.err_read_fd = -1;

            if err_read_total == err_buf.len() || err_read_total > 0 {
                let err_code = if err_read_total == err_buf.len() {
                    i32::from_ne_bytes(err_buf)
                } else {
                    libc::EIO
                };
                // Child failed to execute: reap child process immediately to prevent zombies
                let mut status = 0;
                loop {
                    let w = unsafe { libc::waitpid(child.as_raw(), &mut status, 0) };
                    if w >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
                unsafe {
                    libc::close(master_fd);
                }
                guard.master_fd = -1;
                return Err(PtyError::Fork(format!(
                    "exec failed with errno {} ({})",
                    err_code,
                    std::io::Error::from_raw_os_error(err_code)
                )));
            }

            // Disarm guard: child process successfully executed
            guard.disarmed = true;

            // Set O_NONBLOCK and FD_CLOEXEC on master_fd immediately
            unsafe {
                let fl = libc::fcntl(master_fd, libc::F_GETFL, 0);
                if fl >= 0 {
                    libc::fcntl(master_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let fd_fl = libc::fcntl(master_fd, libc::F_GETFD, 0);
                if fd_fl >= 0 {
                    libc::fcntl(master_fd, libc::F_SETFD, fd_fl | libc::FD_CLOEXEC);
                }
            }

            let child_pid = if child.as_raw() > 0 {
                Some(child.as_raw() as u32)
            } else {
                None
            };
            Ok(PtyMaster {
                fd: master_fd,
                child_pid,
            })
        }
        Err(e) => {
            // guard will drop and close master_fd, slave_fd, err_read_fd, err_write_fd
            Err(PtyError::Fork(e.to_string()))
        }
    }
}

/// Resolves a shell path, falling back through $SHELL, /bin/bash, and /bin/sh if not found.
pub fn resolve_executable_shell(shell_path: &str) -> String {
    let p = std::path::Path::new(shell_path);
    if p.is_absolute() && p.exists() {
        return shell_path.to_string();
    }
    if !p.is_absolute() {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join(shell_path);
                if candidate.exists() {
                    return candidate.to_string_lossy().to_string();
                }
            }
        }
    }

    if let Ok(sh) = std::env::var("SHELL") {
        if std::path::Path::new(&sh).exists() {
            log::warn!(
                "Configured shell '{}' not found. Falling back to $SHELL '{}'",
                shell_path,
                sh
            );
            return sh;
        }
    }

    for candidate in &["/bin/bash", "/usr/bin/bash", "/bin/sh", "/usr/bin/sh"] {
        if std::path::Path::new(candidate).exists() {
            log::warn!(
                "Configured shell '{}' not found. Falling back to '{}'",
                shell_path,
                candidate
            );
            return candidate.to_string();
        }
    }

    shell_path.to_string()
}

fn build_spawn_attempts<'a>(
    resolved_shell: &'a str,
    has_explicit_command: bool,
    effective_dir: Option<&'a str>,
) -> smallvec::SmallVec<[(&'a str, Option<&'a str>); 3]> {
    let mut attempts = smallvec::SmallVec::<[(&str, Option<&str>); 3]>::new();
    attempts.push((resolved_shell, effective_dir));
    if effective_dir.is_some() {
        attempts.push((resolved_shell, None));
    }
    if !has_explicit_command && resolved_shell != "/bin/sh" {
        attempts.push(("/bin/sh", None));
    }
    attempts
}

/// Spawns a terminal shell process with layered fallbacks, skipping identical retries:
/// 1. Resolved executable shell (or explicit command) + validated working directory
/// 2. Same executable + inherited working directory (only when a working directory was applied)
/// 3. Standard `/bin/sh` + inherited working directory (only for shell spawns when shell != `/bin/sh`)
pub fn spawn_terminal_pty(
    shell_path: &str,
    command: Option<&[String]>,
    working_directory: Option<&str>,
) -> Result<PtyMaster, PtyError> {
    spawn_terminal_pty_with_size(shell_path, command, working_directory, None)
}

/// Spawns a terminal shell process with initial window size and layered fallbacks, skipping
/// identical retries (such as `/bin/sh` fallback when an explicit command is supplied, or
/// retrying with `None` when no working directory was applied):
/// 1. Resolved executable shell (or explicit command) + validated working directory
/// 2. Same executable + inherited working directory (only when a working directory was applied)
/// 3. Standard `/bin/sh` + inherited working directory (only for shell spawns when shell != `/bin/sh`)
pub fn spawn_terminal_pty_with_size(
    shell_path: &str,
    command: Option<&[String]>,
    working_directory: Option<&str>,
    initial_size: Option<(u16, u16)>,
) -> Result<PtyMaster, PtyError> {
    let has_explicit_command = command.is_some_and(|args| !args.is_empty());
    let resolved_shell = if has_explicit_command {
        std::borrow::Cow::Borrowed(shell_path)
    } else {
        std::borrow::Cow::Owned(resolve_executable_shell(shell_path))
    };
    let effective_dir = working_directory.filter(|dir| std::path::Path::new(dir).is_dir());

    let attempts = build_spawn_attempts(&resolved_shell, has_explicit_command, effective_dir);
    let mut last_err = None;
    for (shell, dir) in attempts {
        match spawn_process_with_size(shell, command, dir, initial_size) {
            Ok(pty) => return Ok(pty),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| PtyError::Fork("no spawn attempts executed".to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_env_snapshot_reuses_arc_without_invalidation() {
        let _guard = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = get_terminal_env_snapshot();
        let b = get_terminal_env_snapshot();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn test_env_snapshot_refreshes_on_invalidation() {
        let _guard = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const KEY: &str = "VELOX_SNAPSHOT_TEST_VAR";
        unsafe {
            std::env::remove_var(KEY);
        }
        invalidate_terminal_env_cache();
        let before = get_terminal_env_snapshot();
        assert!(
            !before
                .cstrings()
                .iter()
                .any(|cs| cs.to_bytes().starts_with(b"VELOX_SNAPSHOT_TEST_VAR="))
        );

        unsafe {
            std::env::set_var(KEY, "refreshed");
        }
        invalidate_terminal_env_cache();
        let after = get_terminal_env_snapshot();
        assert!(!Arc::ptr_eq(&before, &after));
        assert!(
            after
                .cstrings()
                .iter()
                .any(|cs| cs.to_bytes() == b"VELOX_SNAPSHOT_TEST_VAR=refreshed")
        );
        // Earlier Arc snapshot stays immutable and unaffected.
        assert!(
            !before
                .cstrings()
                .iter()
                .any(|cs| cs.to_bytes().starts_with(b"VELOX_SNAPSHOT_TEST_VAR="))
        );

        unsafe {
            std::env::remove_var(KEY);
        }
        invalidate_terminal_env_cache();
    }

    #[test]
    fn test_env_snapshot_sets_term_and_colorterm_without_duplicates() {
        let snap = get_terminal_env_snapshot();
        let term_entries: Vec<_> = snap
            .cstrings()
            .iter()
            .filter(|cs| cs.to_bytes().starts_with(b"TERM="))
            .collect();
        let colorterm_entries: Vec<_> = snap
            .cstrings()
            .iter()
            .filter(|cs| cs.to_bytes().starts_with(b"COLORTERM="))
            .collect();
        assert_eq!(term_entries.len(), 1);
        assert_eq!(
            term_entries[0].to_bytes(),
            format!("TERM={VELOX_TERM}").as_bytes()
        );
        assert_eq!(colorterm_entries.len(), 1);
        assert_eq!(
            colorterm_entries[0].to_bytes(),
            format!("COLORTERM={VELOX_COLORTERM}").as_bytes()
        );
        assert_eq!(snap.envp_ptrs().len(), snap.len() + 1);
        assert!(snap.envp_ptrs().last().unwrap().is_null());
    }

    #[test]
    fn test_env_snapshot_amortizes_large_env_build() {
        let _guard = ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Legacy HashMap implementation for direct before/after comparison.
        fn build_legacy_hashmap() -> (Vec<CString>, Vec<*const libc::c_char>) {
            use std::os::unix::ffi::OsStrExt;
            let mut env_map: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString> =
                std::env::vars_os().collect();
            env_map.insert("TERM".into(), VELOX_TERM.into());
            env_map.insert("COLORTERM".into(), VELOX_COLORTERM.into());
            let mut env_cstrings = Vec::with_capacity(env_map.len());
            for (k, v) in env_map {
                let mut bytes = k.as_bytes().to_vec();
                bytes.push(b'=');
                bytes.extend_from_slice(v.as_bytes());
                if let Ok(cs) = CString::new(bytes) {
                    env_cstrings.push(cs);
                }
            }
            let mut envp_ptrs: Vec<*const libc::c_char> =
                env_cstrings.iter().map(|s| s.as_ptr()).collect();
            envp_ptrs.push(std::ptr::null());
            (env_cstrings, envp_ptrs)
        }

        // Seed a large synthetic environment (500 extra vars).
        let added_keys: Vec<String> = (0..500).map(|i| format!("VELOX_BENCH_ENV_{i}")).collect();
        unsafe {
            for (i, k) in added_keys.iter().enumerate() {
                std::env::set_var(k, format!("value_payload_{i}_0123456789abcdef"));
            }
        }
        invalidate_terminal_env_cache();
        let _warm = get_terminal_env_snapshot();

        let iters = 200u32;
        let t0 = Instant::now();
        for _ in 0..iters {
            let res = build_legacy_hashmap();
            std::hint::black_box(&res);
        }
        let legacy_per = t0.elapsed() / iters;

        let t1 = Instant::now();
        for _ in 0..iters {
            let res = build_env_cstrings_no_map();
            std::hint::black_box(&res);
        }
        let nomap_per = t1.elapsed() / iters;

        let t2 = Instant::now();
        for _ in 0..iters {
            let snap = get_terminal_env_snapshot();
            std::hint::black_box(&snap);
        }
        let cached_per = t2.elapsed() / iters;

        eprintln!(
            "[pty-env] {} vars | legacy HashMap: {:?}/spawn | no-map build: {:?}/spawn | snapshot hit: {:?}/spawn",
            _warm.len(),
            legacy_per,
            nomap_per,
            cached_per
        );

        unsafe {
            for k in &added_keys {
                std::env::remove_var(k);
            }
        }
        invalidate_terminal_env_cache();
    }

    #[test]
    fn test_build_spawn_attempts_matrix() {
        assert_eq!(
            build_spawn_attempts("/bin/zsh", true, None).as_slice(),
            &[("/bin/zsh", None)]
        );
        assert_eq!(
            build_spawn_attempts("/bin/zsh", true, Some("/tmp")).as_slice(),
            &[("/bin/zsh", Some("/tmp")), ("/bin/zsh", None)]
        );
        assert_eq!(
            build_spawn_attempts("/bin/zsh", false, Some("/tmp")).as_slice(),
            &[
                ("/bin/zsh", Some("/tmp")),
                ("/bin/zsh", None),
                ("/bin/sh", None),
            ]
        );
        assert_eq!(
            build_spawn_attempts("/bin/zsh", false, None).as_slice(),
            &[("/bin/zsh", None), ("/bin/sh", None)]
        );
        assert_eq!(
            build_spawn_attempts("/bin/sh", false, Some("/tmp")).as_slice(),
            &[("/bin/sh", Some("/tmp")), ("/bin/sh", None)]
        );
        assert_eq!(
            build_spawn_attempts("/bin/sh", false, None).as_slice(),
            &[("/bin/sh", None)]
        );
    }

    #[test]
    fn test_spawn_terminal_pty_explicit_missing_command_returns_error() {
        let missing = vec!["/nonexistent_dir_velox_test/no_such_bin_99999".to_string()];
        let err = spawn_terminal_pty("/nonexistent_shell_ignored", Some(&missing), None)
            .expect_err("explicit missing command must fail without /bin/sh fallback")
            .to_string();
        assert!(
            err.contains("errno 2") || err.contains("No such file or directory"),
            "unexpected error: {err}"
        );
    }
}
