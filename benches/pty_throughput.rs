use std::fs::File;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use velox::app::app::{CustomEvent, EventLoopProxy};
use velox::pty::master::PtyMaster;
use velox::pty::reactor::PtyReactor;
use velox::pty::{
    PTY_BUFFER_SIZE, SMALL_PTY_BUFFER_SIZE, acquire_pty_read_buffer,
    acquire_pty_read_buffer_for_len, recycle_pty_buffer,
};

fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

fn process_cpu_us() -> (u64, u64) {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
    }
    let user = (usage.ru_utime.tv_sec as u64) * 1_000_000 + (usage.ru_utime.tv_usec as u64);
    let sys = (usage.ru_stime.tv_sec as u64) * 1_000_000 + (usage.ru_stime.tv_usec as u64);
    (user, sys)
}

fn create_socketpair() -> (Arc<PtyMaster>, File) {
    let mut fds = [0; 2];
    let res = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    assert_eq!(res, 0);
    let pty = Arc::new(PtyMaster::new(fds[0], None));
    let peer = unsafe { File::from_raw_fd(fds[1]) };
    (pty, peer)
}

fn main() {
    println!("=== Velox PTY Throughput & CPU Benchmark ===");

    // 1. Pool Interactive 64-byte Acquire + Read + Recycle Loop (500,000 iterations)
    {
        let iters = 500_000usize;
        let payload = [b'A'; 64];
        // Warm pool
        let warm = acquire_pty_read_buffer_for_len(SMALL_PTY_BUFFER_SIZE);
        recycle_pty_buffer(warm.into_vec());

        let t0 = Instant::now();
        let cpu0 = thread_cpu_ns();
        let mut checksum = 0usize;
        for _ in 0..iters {
            let mut buf = acquire_pty_read_buffer_for_len(SMALL_PTY_BUFFER_SIZE);
            buf.read_with(|spare| {
                // SAFETY: `payload` is 64 initialized bytes and `spare.len() >= 4096`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        payload.as_ptr(),
                        spare.as_mut_ptr() as *mut u8,
                        payload.len(),
                    );
                }
                Ok(payload.len())
            })
            .unwrap();
            let v = buf.into_vec();
            checksum = checksum.wrapping_add(v[0] as usize + v.len());
            recycle_pty_buffer(v);
        }
        let cpu_ms = (thread_cpu_ns() - cpu0) as f64 / 1_000_000.0;
        let elapsed = t0.elapsed();
        std::hint::black_box(checksum);
        println!(
            "1. Pool Interactive 64B ({} iters): wall={:?}, cpu={:.2}ms ({:.2} M ops/s)",
            iters,
            elapsed,
            cpu_ms,
            (iters as f64 / 1_000_000.0) / elapsed.as_secs_f64()
        );
    }

    // 2. Pool Bulk 64 KiB Acquire + Copy + Recycle Loop (50,000 iterations = 3.2 GiB)
    {
        let iters = 50_000usize;
        let payload = vec![b'B'; PTY_BUFFER_SIZE];
        let warm = acquire_pty_read_buffer();
        recycle_pty_buffer(warm.into_vec());

        let t0 = Instant::now();
        let cpu0 = thread_cpu_ns();
        let mut checksum = 0usize;
        for _ in 0..iters {
            let mut buf = acquire_pty_read_buffer();
            buf.read_with(|spare| {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        payload.as_ptr(),
                        spare.as_mut_ptr() as *mut u8,
                        PTY_BUFFER_SIZE,
                    );
                }
                Ok(PTY_BUFFER_SIZE)
            })
            .unwrap();
            let v = buf.into_vec();
            checksum = checksum.wrapping_add(v[0] as usize + v[PTY_BUFFER_SIZE - 1] as usize);
            recycle_pty_buffer(v);
        }
        let cpu_ms = (thread_cpu_ns() - cpu0) as f64 / 1_000_000.0;
        let elapsed = t0.elapsed();
        std::hint::black_box(checksum);
        let gb = (iters * PTY_BUFFER_SIZE) as f64 / (1024.0 * 1024.0 * 1024.0);
        println!(
            "2. Pool Bulk 64KiB ({} iters, {:.2} GiB): wall={:?}, cpu={:.2}ms ({:.2} GiB/s)",
            iters,
            gb,
            elapsed,
            cpu_ms,
            gb / elapsed.as_secs_f64()
        );
    }

    // 3. End-to-End PtyReactor Interactive Stream (20,000 x 64-byte batches)
    {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");
        let (pty, mut peer) = create_socketpair();
        reactor.register(1, 0, 1, pty).unwrap();

        let batches = 20_000usize;
        let msg = [b'I'; 64];
        let total_bytes = batches * msg.len();

        let (u0, s0) = process_cpu_us();
        let t0 = Instant::now();

        let writer = thread::spawn(move || {
            for i in 0..batches {
                peer.write_all(&msg).unwrap();
                if i % 32 == 31 {
                    std::hint::spin_loop();
                }
            }
            drop(peer);
        });

        let mut received = 0usize;
        let mut events = 0usize;
        while received < total_bytes {
            match receiver.recv_timeout(Duration::from_secs(5)) {
                Ok(CustomEvent::PtyData { data, .. }) => {
                    received += data.len();
                    events += 1;
                    recycle_pty_buffer(data);
                }
                Ok(CustomEvent::PtyExit { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("interactive recv failed: {}", e),
            }
        }
        writer.join().unwrap();
        let elapsed = t0.elapsed();
        let (u1, s1) = process_cpu_us();
        reactor.shutdown();

        println!(
            "3. PtyReactor Interactive ({} bytes in {} events): wall={:?}, proc_user_cpu={:.2}ms, proc_sys_cpu={:.2}ms ({:.2} MB/s)",
            received,
            events,
            elapsed,
            (u1 - u0) as f64 / 1000.0,
            (s1 - s0) as f64 / 1000.0,
            (received as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64()
        );
    }

    // 4. End-to-End PtyReactor Bulk Stream (256 MiB)
    {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");
        let (pty, mut peer) = create_socketpair();
        reactor.register(1, 0, 2, pty).unwrap();

        let total_bytes = 256 * 1024 * 1024usize;
        let chunk = vec![b'Z'; 64 * 1024];
        let chunks = total_bytes / chunk.len();

        let (u0, s0) = process_cpu_us();
        let t0 = Instant::now();

        let writer = thread::spawn(move || {
            for _ in 0..chunks {
                peer.write_all(&chunk).unwrap();
            }
            drop(peer);
        });

        let mut received = 0usize;
        let mut events = 0usize;
        while received < total_bytes {
            match receiver.recv_timeout(Duration::from_secs(15)) {
                Ok(CustomEvent::PtyData { data, .. }) => {
                    received += data.len();
                    events += 1;
                    recycle_pty_buffer(data);
                }
                Ok(CustomEvent::PtyExit { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("bulk recv failed: {}", e),
            }
        }
        writer.join().unwrap();
        let elapsed = t0.elapsed();
        let (u1, s1) = process_cpu_us();
        reactor.shutdown();

        println!(
            "4. PtyReactor Bulk (256 MiB in {} events): wall={:?}, proc_user_cpu={:.2}ms, proc_sys_cpu={:.2}ms ({:.2} MB/s)",
            events,
            elapsed,
            (u1 - u0) as f64 / 1000.0,
            (s1 - s0) as f64 / 1000.0,
            (received as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64()
        );
    }

    println!("=== PTY Throughput Benchmark Complete ===");
}
