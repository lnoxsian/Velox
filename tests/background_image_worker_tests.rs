//! The background picture, loaded and scaled on the image thread.

mod kitty_support;

use kitty_support::*;
use velox::config::config::{BackgroundAlign, BackgroundImageMode};
use velox::graphics::worker;
use velox::renderer::background::BackgroundSettings;

#[test]
fn arrives_after_the_first_frame() {
    worker::enable(1, || {});
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("picture.png");
    let mut encoder = png::Encoder::new(std::fs::File::create(&file).unwrap(), 800, 700);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header().unwrap().write_image_data(&rgba(800, 700)).unwrap();

    let (mut s, mut term) = Screen::new(0.7);
    term.feed(b"text");
    let plain = s.check(&mut term, "no picture");

    // Keep the worker busy, so that nothing can be ready yet.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let mut blocker = worker::Task::new(0, move || {
        let _ = released.recv();
    });
    assert!(blocker.enqueue());
    s.background = Some(BackgroundSettings::new(
        &file,
        0.0,
        BackgroundImageMode::ScaleAndCrop,
        (BackgroundAlign::Center, BackgroundAlign::Center),
    ));
    let (mut renderer, _) = Screen::new(0.7);
    let first = s.draw(&mut renderer.renderer, &term);
    assert!(first == plain, "the plain background is shown at first");
    assert!(renderer.renderer.is_scaling_images());
    release.send(()).unwrap();

    let settled = s.draw_settled(&mut renderer.renderer, &term);
    assert!(settled != plain);
    assert!(settled == s.check(&mut term, "picture"));

    // A resize shows a rough version at once, and outdated sizes never appear.
    for (w, h) in [(300, 200), (250, 133), (VIEW.0, VIEW.1)] {
        renderer.renderer.resize(w, h);
        assert!(s.draw(&mut renderer.renderer, &term) != vec![plain[0]; (w * h) as usize]);
    }
    assert!(renderer.renderer.is_scaling_images());
    assert!(s.draw_settled(&mut renderer.renderer, &term) == settled);

    s.background = None;
    assert!(s.draw_settled(&mut renderer.renderer, &term) == plain);
}
