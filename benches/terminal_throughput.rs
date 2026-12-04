use std::sync::Arc;
use std::time::{Duration, Instant};
use velox::app::app::{App, CustomEvent, WindowState};
use velox::pty::master::PtyMaster;
use velox::screen::scrollback::Scrollback;
use velox::terminal::terminal::Terminal;

fn main() {
    println!("=== Velox Terminal Throughput & Grid Benchmark Suite ===");

    // 1. Pure ASCII Streaming Throughput (e.g. cat large logs / text files)
    {
        let mut term = Terminal::new(120, 40);
        let chunk_size = 64 * 1024; // 64 KB chunk
        let mut ascii_chunk = Vec::with_capacity(chunk_size);
        for i in 0..chunk_size {
            let ch = if i % 80 == 79 {
                b'\n'
            } else {
                32 + ((i % 94) as u8)
            };
            ascii_chunk.push(ch);
        }

        let total_bytes = 100 * 1024 * 1024; // 100 MB
        let iterations = total_bytes / chunk_size;

        let start = Instant::now();
        for _ in 0..iterations {
            term.feed(&ascii_chunk);
        }
        let elapsed = start.elapsed();
        let mb_per_sec = (total_bytes as f64 / 1_048_576.0) / elapsed.as_secs_f64();
        let mchars_per_sec = (total_bytes as f64 / 1_000_000.0) / elapsed.as_secs_f64();
        println!(
            "1. Plain ASCII Stream (100 MB): {:?} total -> {:.2} MB/s ({:.2} million chars/sec)",
            elapsed, mb_per_sec, mchars_per_sec
        );
    }

    // 2. Heavy ANSI SGR Colored Text Streaming (e.g. syntax-highlighted build logs / htop)
    {
        let mut term = Terminal::new(120, 40);
        let mut sgr_chunk = Vec::new();
        for line in 0..500 {
            sgr_chunk.extend_from_slice(format!("\x1b[1;3{}m[Velox Line {}]\x1b[0m \x1b[38;2;100;200;255mSyntax Highlighted Output Token\x1b[0m\r\n", (line % 6) + 1, line).as_bytes());
        }

        let total_iterations = 2000;
        let total_bytes = sgr_chunk.len() * total_iterations;

        let start = Instant::now();
        for _ in 0..total_iterations {
            term.feed(&sgr_chunk);
        }
        let elapsed = start.elapsed();
        let mb_per_sec = (total_bytes as f64 / 1_048_576.0) / elapsed.as_secs_f64();
        let lines_per_sec = (500.0 * total_iterations as f64) / elapsed.as_secs_f64();
        println!(
            "2. ANSI SGR 24-bit Color Stream ({} MB): {:?} total -> {:.2} MB/s ({:.2} thousand lines/sec)",
            total_bytes / 1_048_576,
            elapsed,
            mb_per_sec,
            lines_per_sec / 1000.0
        );
    }

    // 3. CSI Cursor Movements & Screen Editing (e.g. Vim, Neovim, Tmux, Nano)
    {
        let mut term = Terminal::new(120, 40);
        let mut csi_script = Vec::new();
        for row in 1..=40 {
            for col in (1..=120).step_by(10) {
                csi_script.extend_from_slice(format!("\x1b[{};{}H\x1b[KText", row, col).as_bytes());
            }
        }

        let total_iterations = 2000;
        let total_ops = 40 * 12 * total_iterations;

        let start = Instant::now();
        for _ in 0..total_iterations {
            term.feed(&csi_script);
        }
        let elapsed = start.elapsed();
        let ops_per_sec = (total_ops as f64) / elapsed.as_secs_f64();
        println!(
            "3. CSI Cursor Jump & Line Erase ({} ops): {:?} total -> {:.2} million ops/sec",
            total_ops,
            elapsed,
            ops_per_sec / 1_000_000.0
        );
    }

    // 4. Memory Grid Scrolling & Scrollback Push (100,000 scrolled lines)
    {
        let mut term = Terminal::new(120, 40);
        let lines_to_scroll = 100_000;
        let line_data = b"The quick brown fox jumps over the lazy dog 1234567890! Velox Terminal Fast Scrollback Engine\r\n";

        let start = Instant::now();
        for _ in 0..lines_to_scroll {
            term.feed(line_data);
        }
        let elapsed = start.elapsed();
        let lines_per_sec = (lines_to_scroll as f64) / elapsed.as_secs_f64();
        println!(
            "4. Grid Scroll & Scrollback Push ({} lines): {:?} total -> {:.2} thousand lines/sec",
            lines_to_scroll,
            elapsed,
            lines_per_sec / 1000.0
        );
    }

    // 5. UTF-8 Multi-byte Characters (CJK, Symbols, Emojis)
    {
        let mut term = Terminal::new(120, 40);
        let utf8_payload =
            "Velox 终端模拟器 🦀 🚀 高性能 Rust Terminal 🌟 [中文字符测试] \u{f07b} 📁\r\n"
                .as_bytes();
        let iterations = 50_000;

        let start = Instant::now();
        for _ in 0..iterations {
            term.feed(utf8_payload);
        }
        let elapsed = start.elapsed();
        let lines_per_sec = (iterations as f64) / elapsed.as_secs_f64();
        println!(
            "5. UTF-8 CJK & Emoji Stream ({} lines): {:?} total -> {:.2} thousand lines/sec",
            iterations,
            elapsed,
            lines_per_sec / 1000.0
        );
    }

    // 6. Event-Loop + Render Tick Latency Under Scrollback Paging Burst (512-row boundaries)
    {
        let (mut app, proxy) = App::create_test_app();
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 120, 40);
        let window_id = ws.window_id;
        let tab_id = ws.tabs[0].id;
        let pane_id = ws.tabs[0].active_pane_id;
        ws.tabs[0].active_pane_mut().terminal.grid.scrollback = Scrollback::new(200, true);
        app.insert_test_window(ws);

        // Build a 512-line colored PTY payload (~50 KB) so every tick crosses a 512-row paging boundary.
        let mut burst_payload = Vec::with_capacity(512 * 110);
        for line in 0..512 {
            burst_payload.extend_from_slice(
                format!(
                    "\x1b[1;3{}m[Tick Line {:04}]\x1b[0m \x1b[38;2;120;210;255mScrollback paging burst payload row data 0123456789ABCDEF\x1b[0m\r\n",
                    (line % 6) + 1,
                    line
                )
                .as_bytes(),
            );
        }

        // Warmup 5 ticks
        for _ in 0..5 {
            app.drain_custom_events_with_first(Some(CustomEvent::PtyData {
                window_id,
                tab_id,
                pane_id,
                data: burst_payload.clone(),
            }));
            if let Some(w) = app.window_mut(window_id) {
                w.draw();
                w.needs_redraw = false;
            }
        }

        let ticks = 100usize;
        let mut drain_latencies_us = Vec::with_capacity(ticks);
        let mut tick_latencies_us = Vec::with_capacity(ticks);

        for _ in 0..ticks {
            // Queue 4 x 128-line events (~512 lines total per event-loop tick)
            for chunk in burst_payload.chunks(burst_payload.len() / 4) {
                let _ = proxy.send(CustomEvent::PtyData {
                    window_id,
                    tab_id,
                    pane_id,
                    data: chunk.to_vec(),
                });
            }

            let t0 = Instant::now();
            app.drain_custom_events_with_first(None);
            let drain_elapsed = t0.elapsed();

            if let Some(w) = app.window_mut(window_id) {
                if w.needs_redraw {
                    w.draw();
                    w.needs_redraw = false;
                }
            }
            let total_elapsed = t0.elapsed();

            drain_latencies_us.push(drain_elapsed.as_secs_f64() * 1_000_000.0);
            tick_latencies_us.push(total_elapsed.as_secs_f64() * 1_000_000.0);
        }

        let summarize = |mut samples: Vec<f64>| -> (f64, f64, f64, f64, f64) {
            samples.sort_by(|a, b| a.total_cmp(b));
            let mean = samples.iter().sum::<f64>() / samples.len() as f64;
            let p50 = samples[samples.len() / 2];
            let p95 = samples[(samples.len() * 95) / 100];
            let p99 = samples[(samples.len() * 99) / 100];
            let max = *samples.last().unwrap_or(&0.0);
            (mean, p50, p95, p99, max)
        };

        let (d_mean, d_p50, d_p95, d_p99, d_max) = summarize(drain_latencies_us);
        let (t_mean, t_p50, t_p95, t_p99, t_max) = summarize(tick_latencies_us);

        println!(
            "6a. Event-Loop PTY Drain Latency ({} x 512-line bursts): mean={:.1}us p50={:.1}us p95={:.1}us p99={:.1}us max={:.1}us",
            ticks, d_mean, d_p50, d_p95, d_p99, d_max
        );
        println!(
            "6b. Event-Loop + Render Tick Latency ({} x 512-line bursts): mean={:.1}us p50={:.1}us p95={:.1}us p99={:.1}us max={:.1}us",
            ticks, t_mean, t_p50, t_p95, t_p99, t_max
        );
        let _ = Duration::ZERO;
    }

    println!("=== Benchmark Complete ===");
}
