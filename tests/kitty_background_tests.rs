//! Kitty graphics with images decoded and scaled on the background thread, which is turned on for
//! the whole process here, and the memory limit shared by all terminals.

mod kitty_support;

use kitty_support::*;
use std::sync::{Mutex, MutexGuard};
use velox::graphics::{live_image_bytes, worker};
use velox::terminal::enforce_total_limit;
use velox::terminal::terminal::Terminal;

/// Tests share the worker and the count of image memory, so they take turns.
fn background() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    worker::enable(1, || {});
    turn
}

/// Keeps the worker busy until dropped, so that images sent meanwhile stay pending.
struct HeldWorker {
    _release: std::sync::mpsc::Sender<()>,
    _task: worker::Task<()>,
}

fn hold_worker() -> HeldWorker {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let mut task = worker::Task::new(0, move || {
        let _ = released.recv();
    });
    // Work abandoned by an earlier test may still be finishing.
    wait_for(|| task.enqueue());
    HeldWorker { _release: release, _task: task }
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header().unwrap().write_image_data(&rgba(w, h)).unwrap();
    out
}

fn ok(id: u32) -> String {
    format!("\x1b_Gi={id};OK\x1b\\")
}

#[test]
fn placed_at_once_and_filled_in_later() {
    let _turn = background();
    let mut term = terminal(80, 24);
    let _held = hold_worker();
    term.feed(&command("a=T,i=1,f=100", &png(2000, 300)));
    assert_eq!(take_reply(&mut term), "", "no reply before the image was decoded");
    let store = term.grid.graphics.as_ref().unwrap();
    assert_eq!((store.placements().len(), store.total_bytes()), (1, 2000 * 300 * 4));
    assert_eq!(term.grid.cursor.y, 15, "the cursor moved past the image");
    term.grid.clear_damage();
    term.settle_graphics();
    assert_eq!(take_reply(&mut term), ok(1));
    assert!(term.grid.damage.is_dirty(0));
    assert_eq!(shown_pixels(&term, 1).len(), 2000 * 300);
}

#[test]
fn replies_keep_their_order() {
    let _turn = background();
    let _held = hold_worker();
    let mut term = terminal(80, 24);
    term.feed(&command("a=t,i=1,f=100", &png(900, 900)));
    term.feed(&command("a=p,i=1,p=5", &[]));
    term.feed(&command("a=p,i=77", &[]));
    term.feed(&command("a=f,i=1,f=32,s=1,v=1", &[1, 2, 3, 4]));
    term.feed(&command("a=f,i=1,f=32,s=1,v=1", &[1, 2]));
    term.feed(&command("a=q,i=6,f=24,s=1,v=1", &[1, 2, 3]));
    term.feed(b"\x1b[c");
    let expected = ok(1)
        + "\x1b_Gi=1,p=5;OK\x1b\\"
        + "\x1b_Gi=77;ENOENT:image not found\x1b\\"
        + &ok(1)
        + "\x1b_Gi=1;ENODATA:insufficient image data\x1b\\"
        + &ok(6)
        + "\x1b[?62;c";
    assert_eq!(take_reply(&mut term), expected);
}

#[test]
fn silent_images_never_hold_up_other_replies() {
    let _turn = background();
    let _held = hold_worker();
    let mut term = terminal(80, 24);
    term.feed(&command("a=T,i=1,q=2,f=100", &png(3000, 1000)));
    term.feed(b"\x1b[5n");
    assert_eq!(take_reply(&mut term), "\x1b[0n");
    term.settle_graphics();
    assert_eq!(take_reply(&mut term), "");
}

#[test]
fn deleted_and_replaced_images_stay_gone() {
    let _turn = background();
    let before = live_image_bytes();
    let mut term = terminal(80, 24);
    for _ in 0..10 {
        term.feed(&command("a=T,i=1,q=2,C=1,f=100", &png(700, 500)));
    }
    term.feed(&command("a=T,i=1,q=2,C=1,f=32,s=1,v=1", &[255; 4]));
    term.feed(&command("a=T,i=2,f=100", &png(700, 500)));
    term.feed(b"\x1b_Ga=d,d=I,i=2\x1b\\");
    term.settle_graphics();
    assert_eq!(take_reply(&mut term), ok(2));
    assert_eq!(shown_pixels(&term, 1), [u32::MAX]);
    assert_eq!(term.grid.graphics.as_ref().unwrap().image_count(), 1);

    // Reset, or the pane being closed, while decoding.
    term.feed(&command("a=T,i=3,f=100", &png(900, 900)));
    term.feed(b"\x1bc");
    term.settle_graphics();
    assert!(term.grid.graphics.is_none());
    term.feed(&command("a=T,i=4,f=100", &png(900, 900)));
    drop(term);
    wait_for(|| live_image_bytes() == before);
}

/// Waits for the worker to drop what it was still holding.
fn wait_for(mut done: impl FnMut() -> bool) {
    for _ in 0..5000 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("still waiting after 5 seconds");
}

#[test]
fn broken_images_disappear_again() {
    let _turn = background();
    let mut data = png(600, 600);
    data.truncate(data.len() / 2);
    let (mut screen, mut term) = Screen::new(1.0);
    let blank = screen.check(&mut term, "blank");
    let held = hold_worker();
    term.feed(&command("a=T,i=1,C=1,f=100", &data));
    assert!(term.grid.graphics.is_some());
    assert!(screen.check(&mut term, "pending") == blank);
    term.settle_graphics();
    assert_eq!(take_reply(&mut term), "\x1b_Gi=1;EBADPNG:invalid PNG data\x1b\\");
    assert!(term.grid.graphics.is_none());
    drop(held);
    assert!(screen.check(&mut term, "removed") == blank);
}

#[test]
fn overload_slows_the_client_instead_of_using_more_memory() {
    let _turn = background();
    let data = png(2000, 1000); // 8 MB decoded
    let mut term = terminal(80, 24);
    let before = live_image_bytes();
    for _ in 0..40 {
        term.feed(&command("a=T,q=2,C=1,f=100", &data));
        // 128 MB stored, 64 MB in the queue.
        assert!(live_image_bytes() - before <= 200 * 1024 * 1024);
    }
    term.settle_graphics();
    assert!(term.grid.graphics.as_ref().unwrap().total_bytes() <= 128 * 1024 * 1024);
}

#[test]
fn compressed_frames_of_unknown_size_do_not_pile_up() {
    use std::io::Write;
    let _turn = background();
    let mut packer = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    packer.write_all(&png(2000, 1000)).unwrap();
    let frame = command("a=f,i=1,r=1,q=2,f=100,o=z", &packer.finish().unwrap());
    let mut term = terminal(80, 24);
    term.feed(&command("a=t,i=1,q=2,f=100", &png(2000, 1000)));
    term.settle_graphics();
    term.feed(&command("a=t,i=2,q=2,f=100", &png(2000, 1000))); // something to wait for
    for _ in 0..12 {
        term.feed(&frame);
        assert!(live_image_bytes() <= 80 * 1024 * 1024);
    }
}

#[test]
fn total_limit_gives_up_hidden_images_first() {
    let _turn = background();
    wait_for(|| live_image_bytes() == 0);
    let (mut front, mut back) = (terminal(80, 24), terminal(80, 24));
    let image = |term: &mut Terminal, id: u32, action: char| {
        let control = format!("a={action},i={id},q=2,C=1,f=32,s=100,v=100"); // 40,000 bytes
        term.feed(&command(&control, &rgba(100, 100)));
        term.settle_graphics();
    };
    image(&mut front, 1, 'T');
    image(&mut front, 2, 't');
    image(&mut back, 3, 'T');
    image(&mut back, 4, 'T');
    image(&mut front, 5, 'T');
    wait_for(|| live_image_bytes() == 200_000);
    let ids = |term: &Terminal| -> Vec<u32> {
        let store = term.grid.graphics.as_ref();
        (1..=5).filter(|&id| store.is_some_and(|s| s.image_by_id(id).is_some())).collect()
    };
    let mut enforce = |limit: usize| {
        let evicted = enforce_total_limit(&mut [(&mut front, true), (&mut back, false)], limit);
        assert!(live_image_bytes() <= limit);
        (evicted, ids(&front), ids(&back))
    };
    assert_eq!(enforce(200_000), (false, vec![1, 2, 5], vec![3, 4]));
    assert_eq!(enforce(160_000), (true, vec![1, 5], vec![3, 4]), "not displayed anywhere");
    assert_eq!(enforce(100_000), (true, vec![1, 5], vec![]), "on a hidden screen");
    assert_eq!(enforce(40_000), (true, vec![5], vec![]), "the oldest");
    assert_eq!(enforce(0), (true, vec![], vec![]));
    assert_eq!(live_image_bytes(), 0);
}

#[test]
fn random_commands_with_work_in_flight() {
    let _turn = background();
    random_commands(150);
}
