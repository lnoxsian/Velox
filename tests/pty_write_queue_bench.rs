use std::collections::VecDeque;
use std::time::Instant;
use velox::pty::reactor::MAX_PTY_WRITE_QUEUE_BYTES;

/// Current implementation in `src/pty/reactor.rs`.
#[derive(Default)]
struct ByteDequeQueue {
    buf: VecDeque<u8>,
}

impl ByteDequeQueue {
    fn push_owned(&mut self, data: Vec<u8>, offset: usize) -> usize {
        if offset >= data.len() {
            return 0;
        }
        let rem = &data[offset..];
        let avail = MAX_PTY_WRITE_QUEUE_BYTES.saturating_sub(self.buf.len());
        let to_queue = rem.len().min(avail);
        let dropped = rem.len() - to_queue;
        if to_queue > 0 {
            self.buf.extend(&rem[..to_queue]);
        }
        dropped
    }

    fn drain_all_with_pattern(&mut self, pattern: &[usize], out: &mut Vec<u8>) -> usize {
        let mut syscalls = 0usize;
        let mut pat_idx = 0usize;
        while !self.buf.is_empty() {
            let (first, _) = self.buf.as_slices();
            let take = first.len().min(pattern[pat_idx % pattern.len()]);
            pat_idx += 1;
            out.extend_from_slice(&first[..take]);
            self.buf.drain(..take);
            syscalls += 1;
        }
        syscalls
    }
}

/// Candidate owned-chunk implementation.
#[derive(Default)]
struct ChunkQueue {
    chunks: VecDeque<(Vec<u8>, usize)>,
    total_bytes: usize,
}

impl ChunkQueue {
    fn push_owned(&mut self, mut data: Vec<u8>, offset: usize) -> usize {
        if offset >= data.len() {
            return 0;
        }
        let rem_len = data.len() - offset;
        let avail = MAX_PTY_WRITE_QUEUE_BYTES.saturating_sub(self.total_bytes);
        let to_queue = rem_len.min(avail);
        let dropped = rem_len - to_queue;
        if to_queue > 0 {
            if to_queue < rem_len {
                data.truncate(offset + to_queue);
            }
            self.chunks.push_back((data, offset));
            self.total_bytes += to_queue;
        }
        dropped
    }

    fn drain_all_with_pattern(&mut self, pattern: &[usize], out: &mut Vec<u8>) -> usize {
        let mut syscalls = 0usize;
        let mut pat_idx = 0usize;
        while self.total_bytes > 0 {
            let first = self
                .chunks
                .front()
                .map(|(c, off)| &c[*off..])
                .unwrap_or(&[]);
            let take = first.len().min(pattern[pat_idx % pattern.len()]);
            pat_idx += 1;
            out.extend_from_slice(&first[..take]);
            self.consume(take);
            syscalls += 1;
        }
        syscalls
    }

    fn consume(&mut self, mut n: usize) {
        n = n.min(self.total_bytes);
        self.total_bytes -= n;
        while n > 0 {
            let Some((chunk, offset)) = self.chunks.front_mut() else {
                break;
            };
            let avail = chunk.len() - *offset;
            if n >= avail {
                n -= avail;
                self.chunks.pop_front();
            } else {
                *offset += n;
                break;
            }
        }
    }
}

/// Candidate owned-chunk implementation with small-chunk coalescing (for small-write storms).
#[derive(Default)]
struct CoalescingChunkQueue {
    chunks: VecDeque<(Vec<u8>, usize)>,
    total_bytes: usize,
}

const SMALL_COALESCE_CAP: usize = 4096;

impl CoalescingChunkQueue {
    fn push_owned(&mut self, mut data: Vec<u8>, offset: usize) -> usize {
        if offset >= data.len() {
            return 0;
        }
        let rem_len = data.len() - offset;
        let avail = MAX_PTY_WRITE_QUEUE_BYTES.saturating_sub(self.total_bytes);
        let to_queue = rem_len.min(avail);
        let dropped = rem_len - to_queue;
        if to_queue > 0 {
            if to_queue <= SMALL_COALESCE_CAP
                && let Some((back, _)) = self.chunks.back_mut()
                && back.len() + to_queue <= SMALL_COALESCE_CAP
            {
                back.extend_from_slice(&data[offset..offset + to_queue]);
            } else {
                if to_queue < rem_len {
                    data.truncate(offset + to_queue);
                }
                self.chunks.push_back((data, offset));
            }
            self.total_bytes += to_queue;
        }
        dropped
    }

    fn drain_all_with_pattern(&mut self, pattern: &[usize], out: &mut Vec<u8>) -> usize {
        let mut syscalls = 0usize;
        let mut pat_idx = 0usize;
        while self.total_bytes > 0 {
            let first = self
                .chunks
                .front()
                .map(|(c, off)| &c[*off..])
                .unwrap_or(&[]);
            let take = first.len().min(pattern[pat_idx % pattern.len()]);
            pat_idx += 1;
            out.extend_from_slice(&first[..take]);
            self.consume(take);
            syscalls += 1;
        }
        syscalls
    }

    fn consume(&mut self, mut n: usize) {
        n = n.min(self.total_bytes);
        self.total_bytes -= n;
        while n > 0 {
            let Some((chunk, offset)) = self.chunks.front_mut() else {
                break;
            };
            let avail = chunk.len() - *offset;
            if n >= avail {
                n -= avail;
                self.chunks.pop_front();
            } else {
                *offset += n;
                break;
            }
        }
    }
}

fn run_workload(name: &str, chunks: &[Vec<u8>], initial_offset: usize, pattern: &[usize], iters: u32) {
    let total_input: usize = chunks.iter().map(|c| c.len().saturating_sub(initial_offset)).sum();
    let expected_queued = total_input.min(MAX_PTY_WRITE_QUEUE_BYTES);
    let mut out_a = Vec::with_capacity(expected_queued);
    let mut out_b = Vec::with_capacity(expected_queued);
    let mut out_c = Vec::with_capacity(expected_queued);

    // 1. VecDeque<u8>
    let mut enq_a = std::time::Duration::ZERO;
    let mut drn_a = std::time::Duration::ZERO;
    let mut drop_a = 0usize;
    let mut calls_a = 0usize;
    for _ in 0..iters {
        let data: Vec<Vec<u8>> = chunks.to_vec();
        let mut q = ByteDequeQueue::default();
        out_a.clear();
        drop_a = 0;
        let t0 = Instant::now();
        for c in data {
            drop_a += q.push_owned(c, initial_offset);
        }
        enq_a += t0.elapsed();
        let t1 = Instant::now();
        calls_a = q.drain_all_with_pattern(pattern, &mut out_a);
        drn_a += t1.elapsed();
    }

    // 2. ChunkQueue
    let mut enq_b = std::time::Duration::ZERO;
    let mut drn_b = std::time::Duration::ZERO;
    let mut drop_b = 0usize;
    let mut calls_b = 0usize;
    for _ in 0..iters {
        let data: Vec<Vec<u8>> = chunks.to_vec();
        let mut q = ChunkQueue::default();
        out_b.clear();
        drop_b = 0;
        let t0 = Instant::now();
        for c in data {
            drop_b += q.push_owned(c, initial_offset);
        }
        enq_b += t0.elapsed();
        let t1 = Instant::now();
        calls_b = q.drain_all_with_pattern(pattern, &mut out_b);
        drn_b += t1.elapsed();
    }

    // 3. CoalescingChunkQueue
    let mut enq_c = std::time::Duration::ZERO;
    let mut drn_c = std::time::Duration::ZERO;
    let mut drop_c = 0usize;
    let mut calls_c = 0usize;
    for _ in 0..iters {
        let data: Vec<Vec<u8>> = chunks.to_vec();
        let mut q = CoalescingChunkQueue::default();
        out_c.clear();
        drop_c = 0;
        let t0 = Instant::now();
        for c in data {
            drop_c += q.push_owned(c, initial_offset);
        }
        enq_c += t0.elapsed();
        let t1 = Instant::now();
        calls_c = q.drain_all_with_pattern(pattern, &mut out_c);
        drn_c += t1.elapsed();
    }

    assert_eq!(drop_a, drop_b);
    assert_eq!(drop_a, drop_c);
    assert_eq!(out_a, out_b, "ChunkQueue byte mismatch on {name}");
    assert_eq!(out_a, out_c, "CoalescingChunkQueue byte mismatch on {name}");

    let ea = enq_a / iters;
    let da = drn_a / iters;
    let eb = enq_b / iters;
    let db = drn_b / iters;
    let ec = enq_c / iters;
    let dc = drn_c / iters;

    eprintln!("\n=== {name} (queued={expected_queued} B, dropped={drop_a} B, iters={iters}) ===");
    eprintln!(
        "  VecDeque<u8>          : enqueue={:>10?} | drain={:>10?} | total={:>10?} | writes={calls_a}",
        ea,
        da,
        ea + da
    );
    eprintln!(
        "  ChunkQueue            : enqueue={:>10?} | drain={:>10?} | total={:>10?} | writes={calls_b}",
        eb,
        db,
        eb + db
    );
    eprintln!(
        "  CoalescingChunkQueue  : enqueue={:>10?} | drain={:>10?} | total={:>10?} | writes={calls_c}",
        ec,
        dc,
        ec + dc
    );
}

#[test]
fn benchmark_pty_write_queue_representations() {
    // 1. Single 16 MiB paste drained in 32 KiB chunks
    let single_16m = vec![(0..(16 * 1024 * 1024)).map(|i| (i % 251) as u8).collect::<Vec<u8>>()];
    run_workload("1. Single 16 MiB paste (32 KiB drain)", &single_16m, 0, &[32768], 5);

    // 2. Multi-chunk bulk paste: 256 x 64 KiB = 16 MiB, odd short writes
    let multi_chunks: Vec<Vec<u8>> = (0..256)
        .map(|c| (0..(64 * 1024)).map(|i| ((c * 13 + i) % 251) as u8).collect())
        .collect();
    run_workload(
        "2. Multi-chunk 256x64 KiB (odd short writes)",
        &multi_chunks,
        0,
        &[13337, 32768, 1021],
        5,
    );

    // 3. Small-write burst: 16,384 x 16 B = 256 KiB, 32 KiB drain
    let small_chunks: Vec<Vec<u8>> = (0..16384)
        .map(|c| (0..16).map(|i| ((c + i) % 251) as u8).collect())
        .collect();
    run_workload(
        "3. Small-write burst 16384x16 B (32 KiB drain)",
        &small_chunks,
        0,
        &[32768],
        10,
    );

    // 4. Over-limit drop: 20 MiB into 16 MiB cap (20 x 1 MiB)
    let over_cap: Vec<Vec<u8>> = (0..20)
        .map(|c| (0..(1024 * 1024)).map(|i| ((c * 7 + i) % 251) as u8).collect())
        .collect();
    run_workload("4. Over-limit 20 MiB -> 16 MiB cap", &over_cap, 0, &[32768], 5);
}
