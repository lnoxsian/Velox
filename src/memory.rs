/// Platform-specific memory trimming to release unused allocator pages back to the operating system.
/// `malloc_trim` is a glibc extension not available on musl or non-Linux targets.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[inline]
pub fn trim_allocator_memory() {
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[inline]
pub fn trim_allocator_memory() {}
