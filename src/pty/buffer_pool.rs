use std::mem::MaybeUninit;
use std::sync::{Mutex, OnceLock};

pub const PTY_BUFFER_SIZE: usize = 65536;
pub const SMALL_PTY_BUFFER_SIZE: usize = 4096;
pub const MAX_POOLED_BUFFERS: usize = 32;

/// Reusable read buffer that tracks only the initialized/valid byte prefix `[0..len]`.
/// Spare capacity `[len..capacity]` remains uninitialized across pool reuse, avoiding
/// per-acquisition zero-fill (`memset`) while confining `unsafe` to `read_with`.
#[derive(Debug)]
pub struct PtyReadBuffer {
    buf: Vec<u8>,
}

impl PtyReadBuffer {
    /// Creates a `PtyReadBuffer` from an empty `Vec<u8>` retaining its allocated capacity.
    #[inline(always)]
    fn from_cleared_vec(mut buf: Vec<u8>) -> Self {
        buf.clear();
        Self { buf }
    }

    /// Returns the initialized/valid bytes read so far (`[0..len]`).
    #[inline(always)]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.buf.len() == self.buf.capacity()
    }

    /// Appends already-initialized bytes (e.g. when promoting from 4 KiB to 64 KiB).
    #[inline]
    pub fn extend_from_slice(&mut self, src: &[u8]) {
        self.buf.extend_from_slice(src);
    }

    /// Invokes `read_fn` with the uninitialized spare capacity `[len..capacity]` and
    /// advances `len` strictly by the returned byte count `n`.
    #[inline]
    pub fn read_with<F>(&mut self, read_fn: F) -> std::io::Result<usize>
    where
        F: FnOnce(&mut [MaybeUninit<u8>]) -> std::io::Result<usize>,
    {
        let cur_len = self.buf.len();
        let spare = self.buf.spare_capacity_mut();
        let max_read = spare.len();
        let n = read_fn(spare)?;
        assert!(
            n <= max_read,
            "PtyReadBuffer::read_with reported {} bytes exceeding spare capacity {}",
            n,
            max_read
        );
        // SAFETY: `read_fn` succeeded and initialized `spare[..n]`, and `n <= max_read`
        // guarantees `[0..cur_len + n]` is fully initialized within `self.buf.capacity()`.
        unsafe {
            self.buf.set_len(cur_len + n);
        }
        Ok(n)
    }

    /// Consumes this buffer and returns an owned `Vec<u8>` exposing only the `[0..len]`
    /// bytes actually written/read.
    #[inline(always)]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Reusable buffer pool for PTY output reading, avoiding per-read heap allocations.
pub struct PtyBufferPool {
    pool: Mutex<Vec<Vec<u8>>>,
    small_pool: Mutex<Vec<Vec<u8>>>,
}

impl PtyBufferPool {
    pub fn new() -> Self {
        Self {
            pool: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
            small_pool: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
        }
    }

    #[inline]
    pub fn acquire(&self) -> Vec<u8> {
        if let Ok(mut lock) = self.pool.lock()
            && let Some(mut buf) = lock.pop()
        {
            buf.clear();
            buf.resize(PTY_BUFFER_SIZE, 0);
            return buf;
        }
        vec![0u8; PTY_BUFFER_SIZE]
    }

    #[inline]
    pub fn acquire_for_len(&self, len: usize) -> Vec<u8> {
        if len <= SMALL_PTY_BUFFER_SIZE {
            if let Ok(mut lock) = self.small_pool.lock()
                && let Some(mut buf) = lock.pop()
            {
                buf.clear();
                buf.resize(SMALL_PTY_BUFFER_SIZE, 0);
                return buf;
            }
            return vec![0u8; SMALL_PTY_BUFFER_SIZE];
        }
        self.acquire()
    }

    /// Acquires a `PTY_BUFFER_SIZE` read buffer without zero-filling spare capacity.
    #[inline]
    pub fn acquire_read_buffer(&self) -> PtyReadBuffer {
        if let Ok(mut lock) = self.pool.lock()
            && let Some(buf) = lock.pop()
        {
            return PtyReadBuffer::from_cleared_vec(buf);
        }
        PtyReadBuffer::from_cleared_vec(Vec::with_capacity(PTY_BUFFER_SIZE))
    }

    /// Acquires a read buffer sized for `len` without zero-filling spare capacity.
    #[inline]
    pub fn acquire_read_buffer_for_len(&self, len: usize) -> PtyReadBuffer {
        if len <= SMALL_PTY_BUFFER_SIZE {
            if let Ok(mut lock) = self.small_pool.lock()
                && let Some(buf) = lock.pop()
            {
                return PtyReadBuffer::from_cleared_vec(buf);
            }
            return PtyReadBuffer::from_cleared_vec(Vec::with_capacity(SMALL_PTY_BUFFER_SIZE));
        }
        self.acquire_read_buffer()
    }

    #[inline]
    pub fn recycle(&self, mut buf: Vec<u8>) {
        if buf.capacity() >= PTY_BUFFER_SIZE {
            if let Ok(mut lock) = self.pool.lock()
                && lock.len() < MAX_POOLED_BUFFERS
            {
                buf.clear();
                lock.push(buf);
            }
        } else if buf.capacity() >= SMALL_PTY_BUFFER_SIZE {
            if let Ok(mut lock) = self.small_pool.lock()
                && lock.len() < MAX_POOLED_BUFFERS
            {
                buf.clear();
                lock.push(buf);
            }
        }
    }

    pub fn len(&self) -> usize {
        let large = self.pool.lock().map_or(0, |p| p.len());
        let small = self.small_pool.lock().map_or(0, |p| p.len());
        large + small
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for PtyBufferPool {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_PTY_POOL: OnceLock<PtyBufferPool> = OnceLock::new();

#[inline(always)]
pub fn get_pty_buffer_pool() -> &'static PtyBufferPool {
    GLOBAL_PTY_POOL.get_or_init(PtyBufferPool::new)
}

#[inline(always)]
pub fn acquire_pty_buffer() -> Vec<u8> {
    get_pty_buffer_pool().acquire()
}

#[inline(always)]
pub fn acquire_pty_buffer_for_len(len: usize) -> Vec<u8> {
    get_pty_buffer_pool().acquire_for_len(len)
}

#[inline(always)]
pub fn acquire_pty_read_buffer() -> PtyReadBuffer {
    get_pty_buffer_pool().acquire_read_buffer()
}

#[inline(always)]
pub fn acquire_pty_read_buffer_for_len(len: usize) -> PtyReadBuffer {
    get_pty_buffer_pool().acquire_read_buffer_for_len(len)
}

#[inline(always)]
pub fn recycle_pty_buffer(buf: Vec<u8>) {
    get_pty_buffer_pool().recycle(buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_buffer_skips_zero_fill_and_exposes_only_read_bytes() {
        let pool = PtyBufferPool::new();
        // Poison both small (4 KiB) and large (64 KiB) pooled buffers with 0xA5
        pool.recycle(vec![0xA5u8; SMALL_PTY_BUFFER_SIZE]);
        pool.recycle(vec![0xA5u8; PTY_BUFFER_SIZE]);

        let mut small = pool.acquire_read_buffer_for_len(SMALL_PTY_BUFFER_SIZE);
        assert_eq!(small.len(), 0);
        assert!(small.capacity() >= SMALL_PTY_BUFFER_SIZE);

        let n1 = small
            .read_with(|spare| {
                // Verify spare capacity retained the 0xA5 sentinel (no zero-fill occurred)
                assert_eq!(unsafe { spare[0].assume_init() }, 0xA5);
                assert_eq!(unsafe { spare[spare.len() - 1].assume_init() }, 0xA5);
                let msg = b"hello_";
                for (dst, &b) in spare[..msg.len()].iter_mut().zip(msg.iter()) {
                    dst.write(b);
                }
                Ok(msg.len())
            })
            .unwrap();
        assert_eq!(n1, 6);
        assert_eq!(small.as_slice(), b"hello_");

        let n2 = small
            .read_with(|spare| {
                // Remaining spare capacity still retains 0xA5 until written
                assert_eq!(unsafe { spare[0].assume_init() }, 0xA5);
                let msg = b"pty_buf";
                for (dst, &b) in spare[..msg.len()].iter_mut().zip(msg.iter()) {
                    dst.write(b);
                }
                Ok(msg.len())
            })
            .unwrap();
        assert_eq!(n2, 7);

        let vec = small.into_vec();
        assert_eq!(vec.len(), 13);
        assert_eq!(vec.as_slice(), b"hello_pty_buf");

        let mut large = pool.acquire_read_buffer();
        assert_eq!(large.len(), 0);
        assert!(large.capacity() >= PTY_BUFFER_SIZE);
        large
            .read_with(|spare| {
                assert_eq!(unsafe { spare[PTY_BUFFER_SIZE - 1].assume_init() }, 0xA5);
                spare[0].write(b'Z');
                Ok(1)
            })
            .unwrap();
        assert_eq!(large.into_vec(), b"Z");
    }

    #[test]
    fn test_read_buffer_preserves_valid_prefix_on_eof_and_error() {
        let pool = PtyBufferPool::new();
        pool.recycle(vec![0x5Au8; SMALL_PTY_BUFFER_SIZE]);

        let mut buf = pool.acquire_read_buffer_for_len(SMALL_PTY_BUFFER_SIZE);
        buf.read_with(|spare| {
            spare[0].write(b'A');
            spare[1].write(b'B');
            Ok(2)
        })
        .unwrap();

        let err = buf.read_with(|_| Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)));
        assert!(err.is_err());
        assert_eq!(buf.as_slice(), b"AB");

        let eof = buf.read_with(|_| Ok(0)).unwrap();
        assert_eq!(eof, 0);
        assert_eq!(buf.into_vec(), b"AB");
    }

    #[test]
    #[should_panic(expected = "exceeding spare capacity")]
    fn test_read_buffer_panics_if_reader_reports_out_of_bounds_len() {
        let pool = PtyBufferPool::new();
        let mut buf = pool.acquire_read_buffer_for_len(SMALL_PTY_BUFFER_SIZE);
        let over = buf.capacity() + 1;
        let _ = buf.read_with(|_| Ok(over));
    }
}
