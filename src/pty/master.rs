use std::collections::HashSet;
use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct PendingReapTracker {
    pids: HashSet<u32>,
}

impl PendingReapTracker {
    fn insert(&mut self, pid: u32) {
        if is_valid_child_pid(pid) {
            self.pids.insert(pid);
        }
    }

    fn sweep_with(&mut self, mut reap_fn: impl FnMut(u32) -> bool) -> bool {
        if !self.pids.is_empty() {
            self.pids.retain(|&pid| !reap_fn(pid));
        }
        !self.pids.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.pids.len()
    }

    #[cfg(test)]
    fn contains(&self, pid: u32) -> bool {
        self.pids.contains(&pid)
    }
}

static PENDING_REAP_PIDS: OnceLock<Mutex<PendingReapTracker>> = OnceLock::new();
static HAS_PENDING_REAP_PIDS: AtomicBool = AtomicBool::new(false);

fn pending_reap_pids() -> &'static Mutex<PendingReapTracker> {
    PENDING_REAP_PIDS.get_or_init(|| Mutex::new(PendingReapTracker::default()))
}

#[inline]
fn is_valid_child_pid(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|raw| raw > 0)
}

fn try_reap_pid(pid: u32) -> bool {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if raw_pid <= 0 {
        return true;
    }
    let mut status = 0;
    loop {
        let res = unsafe { libc::waitpid(raw_pid, &mut status, libc::WNOHANG) };
        if res == 0 {
            return false;
        }
        if res < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // ECHILD means already reaped or not our child; either way stop tracking.
            return true;
        }
        return true;
    }
}

/// Non-blockingly reaps any previously exited PTY child processes.
/// Returns `true` if any PIDs remain pending reap.
pub fn reap_exited_children() -> bool {
    if !HAS_PENDING_REAP_PIDS.load(Ordering::Acquire) {
        return false;
    }
    let mut pending = pending_reap_pids()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_remaining = pending.sweep_with(try_reap_pid);
    HAS_PENDING_REAP_PIDS.store(has_remaining, Ordering::Release);
    has_remaining
}

/// Returns true if any dropped PTY child processes are still awaiting non-blocking reap.
#[inline]
pub fn has_pending_reap_pids() -> bool {
    HAS_PENDING_REAP_PIDS.load(Ordering::Acquire)
}

/// Attempts an immediate non-blocking waitpid on `pid`, deferring it without eviction if
/// still running/exiting so unreaped child PIDs are never lost.
pub fn reap_child_or_defer(pid: u32) {
    if !is_valid_child_pid(pid) {
        return;
    }
    if try_reap_pid(pid) {
        return;
    }
    let mut pending = pending_reap_pids()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pending.insert(pid);
    HAS_PENDING_REAP_PIDS.store(true, Ordering::Release);
}

/// Terminal size reported to the child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    /// Text area in pixels, used by programs that display images. Zero means unknown.
    pub width_px: u16,
    pub height_px: u16,
}

impl PtySize {
    pub fn with_cell_size(cols: u16, rows: u16, cell_width: u32, cell_height: u32) -> Self {
        let pixels = |cells: u16, cell: u32| {
            u32::from(cells).saturating_mul(cell).min(u32::from(u16::MAX)) as u16
        };
        Self {
            cols,
            rows,
            width_px: pixels(cols, cell_width),
            height_px: pixels(rows, cell_height),
        }
    }
}

impl From<(u16, u16)> for PtySize {
    fn from((cols, rows): (u16, u16)) -> Self {
        Self::with_cell_size(cols, rows, 0, 0)
    }
}

impl From<PtySize> for libc::winsize {
    fn from(size: PtySize) -> Self {
        Self {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.width_px,
            ws_ypixel: size.height_px,
        }
    }
}

#[derive(Debug)]
pub struct PtyMaster {
    pub fd: RawFd,
    pub child_pid: Option<u32>,
}

impl AsRawFd for PtyMaster {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl PtyMaster {
    pub fn dummy() -> Self {
        Self {
            fd: -1,
            child_pid: None,
        }
    }

    pub fn new(fd: RawFd, child_pid: Option<u32>) -> Self {
        if fd >= 0 {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD, 0);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
        Self { fd, child_pid }
    }

    pub fn get_foreground_process_name(&self) -> Option<String> {
        if self.fd < 0 {
            return None;
        }
        let pgid = unsafe { libc::tcgetpgrp(self.fd) };
        if pgid <= 0 {
            return None;
        }
        Self::read_proc_comm(pgid as u32)
    }

    /// Detects if a non-shell program or active child job is currently running in this PTY.
    /// Returns `None` for idle interactive shells or exited processes.
    pub fn running_program_name(&self, shell_path: &str) -> Option<String> {
        if self.fd < 0 {
            return None;
        }

        let pgid = unsafe { libc::tcgetpgrp(self.fd) };
        if pgid > 0 && Some(pgid as u32) != self.child_pid {
            if Self::is_proc_alive(pgid as u32)
                && let Some(comm) = Self::read_proc_comm(pgid as u32)
            {
                return Some(comm);
            }
        }

        if let Some(child_pid) = self.child_pid {
            if !Self::is_proc_alive(child_pid) {
                return None;
            }
            if let Some(comm) = Self::read_proc_comm(child_pid) {
                if !is_interactive_shell_name(&comm, shell_path) {
                    return Some(comm);
                }
                return Self::first_living_child_comm(child_pid);
            }
        }

        None
    }

    fn read_proc_comm(pid: u32) -> Option<String> {
        let mut path_buf = [0u8; 32];
        let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
        write!(cursor, "/proc/{}/comm\0", pid).ok()?;
        let fd = unsafe {
            libc::open(
                path_buf.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }

        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        unsafe {
            libc::close(fd);
        }

        if n > 0 {
            let s = std::str::from_utf8(&buf[..n as usize]).ok()?;
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        None
    }

    fn is_proc_alive(pid: u32) -> bool {
        let mut path_buf = [0u8; 32];
        let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
        if write!(cursor, "/proc/{}/stat\0", pid).is_err() {
            return false;
        }
        let fd = unsafe {
            libc::open(
                path_buf.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return false;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        unsafe {
            libc::close(fd);
        }
        if n <= 0 {
            return false;
        }
        let slice = &buf[..n as usize];
        if let Some(rparen) = slice.iter().rposition(|&b| b == b')')
            && let Some(&state) = slice.get(rparen + 2)
        {
            return state != b'Z' && state != b'X';
        }
        true
    }

    fn first_living_child_in_children_file(path_cstr: &[u8]) -> Option<String> {
        let fd = unsafe {
            libc::open(
                path_cstr.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        let mut buf = [0u8; 512];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        unsafe {
            libc::close(fd);
        }
        if n <= 0 {
            return None;
        }
        let text = std::str::from_utf8(&buf[..n as usize]).ok()?;
        for token in text.split_whitespace() {
            if let Ok(cpid) = token.parse::<u32>()
                && Self::is_proc_alive(cpid)
                && let Some(comm) = Self::read_proc_comm(cpid)
            {
                return Some(comm);
            }
        }
        None
    }

    fn first_living_child_comm(pid: u32) -> Option<String> {
        let mut path_buf = [0u8; 64];
        let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
        if write!(cursor, "/proc/{}/task/{}/children\0", pid, pid).is_ok()
            && let Some(comm) = Self::first_living_child_in_children_file(&path_buf)
        {
            return Some(comm);
        }

        // Fallback for multi-threaded shells (e.g. nushell / pwsh) whose children may belong to another TID.
        let mut dir_buf = [0u8; 32];
        let mut dir_cur = std::io::Cursor::new(&mut dir_buf[..]);
        let Ok(()) = write!(dir_cur, "/proc/{}/task", pid) else {
            return None;
        };
        let dir_len = dir_cur.position() as usize;
        let Ok(task_dir) = std::str::from_utf8(&dir_buf[..dir_len]) else {
            return None;
        };

        let mut pid_buf = [0u8; 16];
        let mut pid_cur = std::io::Cursor::new(&mut pid_buf[..]);
        let _ = write!(pid_cur, "{}", pid);
        let pid_len = pid_cur.position() as usize;
        let pid_str = std::str::from_utf8(&pid_buf[..pid_len]).unwrap_or("");

        if let Ok(entries) = std::fs::read_dir(task_dir) {
            for entry in entries.flatten() {
                let tid_os = entry.file_name();
                let Some(tid_str) = tid_os.to_str() else {
                    continue;
                };
                if tid_str == pid_str {
                    continue;
                }
                let mut tid_path = [0u8; 64];
                let mut cur = std::io::Cursor::new(&mut tid_path[..]);
                if write!(cur, "/proc/{}/task/{}/children\0", pid, tid_str).is_ok()
                    && let Some(comm) = Self::first_living_child_in_children_file(&tid_path)
                {
                    return Some(comm);
                }
            }
        }

        None
    }

    pub fn get_foreground_process_cwd(&self) -> Option<String> {
        if self.fd < 0 {
            return None;
        }
        let pgid = unsafe { libc::tcgetpgrp(self.fd) };
        if pgid > 0 {
            if let Some(cwd) = Self::read_proc_cwd(pgid as u32) {
                return Some(cwd);
            }
        }
        if let Some(child_pid) = self.child_pid {
            if let Some(cwd) = Self::read_proc_cwd(child_pid) {
                return Some(cwd);
            }
        }
        None
    }

    fn read_proc_cwd(pid: u32) -> Option<String> {
        let mut path_buf = [0u8; 32];
        let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
        let _ = write!(cursor, "/proc/{}/cwd\0", pid);

        let mut link_buf = [0u8; 4096];
        let len = unsafe {
            libc::readlink(
                path_buf.as_ptr() as *const libc::c_char,
                link_buf.as_mut_ptr() as *mut libc::c_char,
                link_buf.len() - 1,
            )
        };
        if len > 0 {
            link_buf[len as usize] = 0;
            let s = std::str::from_utf8(&link_buf[..len as usize]).ok()?;
            let p = std::path::Path::new(s);
            if p.is_dir() {
                return Some(s.to_string());
            }
        }
        None
    }

    pub fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        // SAFETY: `&mut [u8]` has identical layout to `&mut [MaybeUninit<u8>]` and
        // `read_uninit` only writes into `buf` without uninitializing any bytes.
        let uninit_buf = unsafe {
            std::slice::from_raw_parts_mut(
                buf.as_mut_ptr() as *mut std::mem::MaybeUninit<u8>,
                buf.len(),
            )
        };
        self.read_uninit(uninit_buf)
    }

    /// Reads up to `buf.len()` bytes directly into uninitialized buffer memory.
    /// On `Ok(n)`, `buf[..n]` is guaranteed to be initialized by the OS kernel (`n <= buf.len()`).
    pub fn read_uninit(&self, buf: &mut [std::mem::MaybeUninit<u8>]) -> std::io::Result<usize> {
        if self.fd < 0 || buf.is_empty() {
            return Ok(0);
        }
        loop {
            let res =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if res >= 0 {
                let n = res as usize;
                debug_assert!(n <= buf.len());
                return Ok(n);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }

    pub fn write(&self, buf: &[u8]) -> std::io::Result<usize> {
        if self.fd < 0 {
            return Ok(buf.len());
        }
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let res =
                unsafe { libc::write(self.fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
            if res >= 0 {
                return Ok(res as usize);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.set_size((cols, rows).into())
    }

    pub fn set_size(&self, size: PtySize) -> std::io::Result<()> {
        if self.fd < 0 {
            return Ok(());
        }
        let ws = libc::winsize::from(size);
        let res = unsafe { libc::ioctl(self.fd, libc::TIOCSWINSZ, &ws) };
        if res < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn set_nonblocking(&self) -> std::io::Result<()> {
        if self.fd < 0 {
            return Ok(());
        }
        let flags = unsafe { libc::fcntl(self.fd, libc::F_GETFL, 0) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let res = unsafe { libc::fcntl(self.fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if res < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for PtyMaster {
    fn drop(&mut self) {
        if self.fd >= 0 {
            let ret = unsafe { libc::close(self.fd) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    log::warn!("PtyMaster close fd {} failed: {}", self.fd, err);
                }
            }
            self.fd = -1;
            if let Some(pid) = self.child_pid {
                reap_child_or_defer(pid);
            }
        }
    }
}

fn is_interactive_shell_name(comm: &str, shell_path: &str) -> bool {
    let clean = comm.trim().strip_prefix('-').unwrap_or(comm.trim());
    if let Some(shell_bin) = std::path::Path::new(shell_path)
        .file_name()
        .and_then(|s| s.to_str())
    {
        let mut end = shell_bin.len().min(15);
        while end > 0 && !shell_bin.is_char_boundary(end) {
            end -= 1;
        }
        let shell_short = &shell_bin[..end];
        if clean.eq_ignore_ascii_case(shell_bin) || clean.eq_ignore_ascii_case(shell_short) {
            return true;
        }
    }
    matches!(
        clean.to_ascii_lowercase().as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "elvish"
            | "xonsh"
            | "pwsh"
            | "osh"
            | "oil"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dummy_running_program_name_is_none() {
        let pty = PtyMaster::dummy();
        assert_eq!(pty.running_program_name("/bin/bash"), None);
    }

    #[test]
    fn test_is_interactive_shell_name() {
        assert!(is_interactive_shell_name("bash", "/bin/zsh"));
        assert!(is_interactive_shell_name("-zsh", "/bin/bash"));
        assert!(is_interactive_shell_name("customsh", "/usr/local/bin/customsh"));
        assert!(!is_interactive_shell_name("vim", "/bin/bash"));
        assert!(!is_interactive_shell_name("sleep", "/bin/zsh"));
        assert!(!is_interactive_shell_name("cargo", "/bin/fish"));
        // Multi-byte UTF-8 straddling byte 15 must not panic
        assert!(!is_interactive_shell_name("python", "/usr/bin/my_shell_name_é_test"));
    }

    #[test]
    fn test_running_program_name_detects_live_process_and_clears_on_exit() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("failed to spawn /bin/sleep");
        let devnull = std::fs::File::open("/dev/null").expect("failed to open /dev/null");
        let pty = PtyMaster::new(std::os::fd::IntoRawFd::into_raw_fd(devnull), Some(child.id()));

        let mut detected = None;
        for _ in 0..50 {
            detected = pty.running_program_name("/bin/bash");
            if detected.as_deref() == Some("sleep") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(detected.as_deref(), Some("sleep"));

        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(pty.running_program_name("/bin/bash"), None);
    }

    #[test]
    fn test_pty_master_drop_reaps_exited_child_no_zombie() {
        let mut child = std::process::Command::new("/bin/true")
            .spawn()
            .expect("failed to spawn /bin/true");
        let pid = child.id();
        // Wait briefly via /proc until child becomes zombie ('Z') before PtyMaster drops
        let stat_path = format!("/proc/{}/stat", pid);
        for _ in 0..50 {
            if let Ok(stat) = std::fs::read_to_string(&stat_path)
                && stat.contains(") Z ")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let devnull = std::fs::File::open("/dev/null").expect("open /dev/null");
        let pty = PtyMaster::new(std::os::fd::IntoRawFd::into_raw_fd(devnull), Some(pid));
        drop(pty);

        // Child must have been reaped by waitpid in PtyMaster::drop (child.try_wait() or kill fails with ECHILD)
        let mut status = 0;
        let res = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
        assert_eq!(res, -1, "reaped child must no longer exist as a zombie");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        // Ensure Rust's Child wrapper does not leak/panic on drop
        let _ = child.try_wait();
    }

    #[test]
    fn test_reap_exited_children_atomic_fast_path() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("failed to spawn sleep");
        let pid = child.id();

        // Child is running, so reap_child_or_defer tracks it and sets HAS_PENDING_REAP_PIDS
        reap_child_or_defer(pid);
        assert!(has_pending_reap_pids());
        assert!(reap_exited_children());

        let _ = child.kill();
        let _ = child.wait();

        // Once reaped/gone, HAS_PENDING_REAP_PIDS clears back to false
        let _ = reap_exited_children();
        if !has_pending_reap_pids() {
            assert!(!reap_exited_children());
        }
    }

    #[test]
    fn test_pending_reap_tracker_never_evicts_past_256() {
        let mut tracker = PendingReapTracker::default();
        let total = 1000u32;
        for pid in 1..=total {
            tracker.insert(pid);
            // Re-inserting duplicates must not inflate count
            tracker.insert(pid);
        }
        assert_eq!(tracker.len(), total as usize);
        // Oldest PID (1) must still be tracked, never evicted
        assert!(tracker.contains(1));
        assert!(tracker.contains(total));

        // Partial sweep reaps only even PIDs and preserves all odd PIDs
        let still_pending = tracker.sweep_with(|pid| pid % 2 == 0);
        assert!(still_pending);
        assert_eq!(tracker.len(), (total / 2) as usize);
        assert!(tracker.contains(1));
        assert!(!tracker.contains(2));

        // Final sweep reaps everything remaining
        let still_pending = tracker.sweep_with(|_| true);
        assert!(!still_pending);
        assert_eq!(tracker.len(), 0);
    }

    #[test]
    fn test_reap_child_or_defer_ignores_invalid_pids() {
        let mut tracker = PendingReapTracker::default();
        tracker.insert(0);
        tracker.insert(u32::MAX);
        assert_eq!(tracker.len(), 0);
        reap_child_or_defer(0);
        reap_child_or_defer(u32::MAX);
    }

    #[test]
    fn test_reap_child_or_defer_reaps_multiple_running_children_without_zombies() {
        let mut children: Vec<std::process::Child> = (0..8)
            .map(|_| {
                std::process::Command::new("/bin/sleep")
                    .arg("5")
                    .spawn()
                    .expect("failed to spawn /bin/sleep")
            })
            .collect();
        let pids: Vec<u32> = children.iter().map(|c| c.id()).collect();

        for &pid in &pids {
            reap_child_or_defer(pid);
        }
        assert!(has_pending_reap_pids());
        assert!(reap_exited_children());

        for child in &mut children {
            let _ = child.kill();
        }

        // Wait until all children become zombies / exit, then reap via deferred reaper
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let _ = reap_exited_children();
            let all_reaped = pids.iter().all(|&pid| {
                let mut status = 0;
                let res = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                res == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
            });
            if all_reaped {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        for &pid in &pids {
            let mut status = 0;
            let res = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            assert_eq!(res, -1, "deferred child {pid} must be reaped (no zombie)");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
        for mut child in children {
            let _ = child.try_wait();
        }
    }
}
