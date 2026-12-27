use super::framebuffer::Framebuffer;
use super::raster::blend_alpha;

/// Direct CPU rasterization for Box Drawing and Block Element characters.
/// Returns `true` if the character was handled as a geometric primitive.
#[inline(always)]
pub fn try_render_primitive(
    c: char,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) -> bool {
    let cp = c as u32;
    // Fast-exit for common ASCII: ordinary ASCII (< 0x7c or 0x7d..0x2500 or > 0x259f) exit immediately
    if (cp < 0x2500 || cp > 0x259f) && cp != 0x7c && !(0xE0B0..=0xE0BF).contains(&cp) {
        return false;
    }

    match c {
        // Full block
        '█' => {
            fb.fill_span(px, py, cell_w, cell_h, fg);
            true
        }
        // Upper half block
        '▀' => {
            let h = cell_h / 2;
            fb.fill_span(px, py, cell_w, h, fg);
            true
        }
        // Lower half block
        '▄' => {
            let h = cell_h / 2;
            let y = py.saturating_add(cell_h.saturating_sub(h));
            fb.fill_span(px, y, cell_w, h, fg);
            true
        }
        // Left half block
        '▌' => {
            let w = cell_w / 2;
            fb.fill_span(px, py, w, cell_h, fg);
            true
        }
        // Right half block
        '▐' => {
            let w = cell_w / 2;
            let x = px.saturating_add(cell_w.saturating_sub(w));
            fb.fill_span(x, py, w, cell_h, fg);
            true
        }

        // Lower eighths:   ▂ ▃ ▄ ▅ ▆ ▇
        '\u{2581}'..='\u{2587}' => {
            let frac = (c as u32 - 0x2580) as f32 / 8.0;
            let h = ((cell_h as f32 * frac).round() as u32).max(1);
            let y = py.saturating_add(cell_h.saturating_sub(h));
            fb.fill_span(px, y, cell_w, h, fg);
            true
        }

        // Upper one eighth
        '▔' => {
            let h = (cell_h / 8).max(1);
            fb.fill_span(px, py, cell_w, h, fg);
            true
        }

        // Left eighths: ▏ ▎ ▍ ▌ ▋ ▊ ▉ (0x258F ..= 0x2589)
        '\u{2589}'..='\u{258F}' => {
            let eighths = 8 - (c as u32 - 0x2588);
            let w = ((cell_w as f32 * (eighths as f32 / 8.0)).round() as u32).max(1);
            fb.fill_span(px, py, w, cell_h, fg);
            true
        }

        // Right one eighth
        '▕' => {
            let w = (cell_w / 8).max(1);
            let x = px.saturating_add(cell_w.saturating_sub(w));
            fb.fill_span(x, py, w, cell_h, fg);
            true
        }

        // Quadrant blocks
        '▖' => {
            // Lower left
            fb.fill_span(px, py.saturating_add(cell_h / 2), cell_w / 2, cell_h - cell_h / 2, fg);
            true
        }
        '▗' => {
            // Lower right
            fb.fill_span(
                px.saturating_add(cell_w / 2),
                py.saturating_add(cell_h / 2),
                cell_w - cell_w / 2,
                cell_h - cell_h / 2,
                fg,
            );
            true
        }
        '▘' => {
            // Upper left
            fb.fill_span(px, py, cell_w / 2, cell_h / 2, fg);
            true
        }
        '▝' => {
            // Upper right
            fb.fill_span(px.saturating_add(cell_w / 2), py, cell_w - cell_w / 2, cell_h / 2, fg);
            true
        }
        '▙' => {
            // Upper left, lower left, lower right
            fb.fill_span(px, py, cell_w / 2, cell_h, fg);
            fb.fill_span(
                px.saturating_add(cell_w / 2),
                py.saturating_add(cell_h / 2),
                cell_w - cell_w / 2,
                cell_h - cell_h / 2,
                fg,
            );
            true
        }
        '▚' => {
            // Upper left and lower right
            fb.fill_span(px, py, cell_w / 2, cell_h / 2, fg);
            fb.fill_span(
                px.saturating_add(cell_w / 2),
                py.saturating_add(cell_h / 2),
                cell_w - cell_w / 2,
                cell_h - cell_h / 2,
                fg,
            );
            true
        }
        '▛' => {
            // Upper left, upper right, lower left
            fb.fill_span(px, py, cell_w, cell_h / 2, fg);
            fb.fill_span(px, py.saturating_add(cell_h / 2), cell_w / 2, cell_h - cell_h / 2, fg);
            true
        }
        '▜' => {
            // Upper left, upper right, lower right
            fb.fill_span(px, py, cell_w, cell_h / 2, fg);
            fb.fill_span(
                px.saturating_add(cell_w / 2),
                py.saturating_add(cell_h / 2),
                cell_w - cell_w / 2,
                cell_h - cell_h / 2,
                fg,
            );
            true
        }
        '▞' => {
            // Upper right and lower left
            fb.fill_span(px.saturating_add(cell_w / 2), py, cell_w - cell_w / 2, cell_h / 2, fg);
            fb.fill_span(px, py.saturating_add(cell_h / 2), cell_w / 2, cell_h - cell_h / 2, fg);
            true
        }
        '▟' => {
            // Lower left, lower right, upper right
            fb.fill_span(px, py.saturating_add(cell_h / 2), cell_w, cell_h - cell_h / 2, fg);
            fb.fill_span(px.saturating_add(cell_w / 2), py, cell_w - cell_w / 2, cell_h / 2, fg);
            true
        }

        // Shades: ░ (25%), ▒ (50%), ▓ (75%)
        '░' | '▒' | '▓' => {
            if px >= fb.width || py >= fb.height || cell_w == 0 || cell_h == 0 {
                return true;
            }
            let max_w = cell_w.min(fb.width.saturating_sub(px));
            let max_h = cell_h.min(fb.height.saturating_sub(py));
            let stride = fb.stride;
            let pixels = fb.as_mut_slice();

            for dy in 0..max_h {
                let y = py.saturating_add(dy);
                let row_offset = (y as usize) * stride;
                for dx in 0..max_w {
                    let x = px.saturating_add(dx);
                    let set = if c == '▒' {
                        x.saturating_add(y).is_multiple_of(2)
                    } else if c == '░' {
                        x.is_multiple_of(2) && y.is_multiple_of(2)
                    } else {
                        !(x.is_multiple_of(2) && y.is_multiple_of(2))
                    };
                    if set {
                        pixels[row_offset + x as usize] = fg;
                    }
                }
            }
            true
        }

        // Box Drawing Characters (U+2500 ..= U+257F) + ASCII vertical pipe
        '\u{2500}'..='\u{257f}' | '|' => render_box_drawing(c, px, py, cell_w, cell_h, fg, fb),

        // Powerline Separators (U+E0B0 ..= U+E0BF)
        '\u{e0b0}'..='\u{e0bf}' => render_powerline(c, px, py, cell_w, cell_h, fg, fb),

        _ => false,
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum LineStyle {
    None,
    Light,
    Heavy,
    Double,
}

#[inline(always)]
fn get_box_drawing_arms(c: char) -> Option<(LineStyle, LineStyle, LineStyle, LineStyle)> {
    use LineStyle::{Double as D, Heavy as H, Light as L, None as N};
    let arms = match c {
        // Straight lines
        '─' => (N, N, L, L),
        '━' => (N, N, H, H),
        '│' | '|' => (L, L, N, N),
        '┃' => (H, H, N, N),

        // Corners: Light / Heavy
        '┌' => (N, L, N, L),
        '┍' => (N, L, N, H),
        '┎' => (N, H, N, L),
        '┏' => (N, H, N, H),
        '┐' => (N, L, L, N),
        '┑' => (N, L, H, N),
        '┒' => (N, H, L, N),
        '┓' => (N, H, H, N),
        '└' => (L, N, N, L),
        '┕' => (L, N, N, H),
        '┖' => (H, N, N, L),
        '┗' => (H, N, N, H),
        '┘' => (L, N, L, N),
        '┙' => (L, N, H, N),
        '┚' => (H, N, L, N),
        '┛' => (H, N, H, N),

        // Tees: Right
        '├' => (L, L, N, L),
        '┝' => (L, L, N, H),
        '┞' => (H, L, N, L),
        '┟' => (L, H, N, L),
        '┠' => (H, H, N, L),
        '┡' => (L, H, N, H),
        '┢' => (H, L, N, H),
        '┣' => (H, H, N, H),

        // Tees: Left
        '┤' => (L, L, L, N),
        '┥' => (L, L, H, N),
        '┦' => (H, L, L, N),
        '┧' => (L, H, L, N),
        '┨' => (H, H, L, N),
        '┩' => (L, H, H, N),
        '┪' => (H, L, H, N),
        '┫' => (H, H, H, N),

        // Tees: Down
        '┬' => (N, L, L, L),
        '┭' => (N, L, H, L),
        '┮' => (N, L, L, H),
        '┯' => (N, L, H, H),
        '┰' => (N, H, L, L),
        '┱' => (N, H, H, L),
        '┲' => (N, H, L, H),
        '┳' => (N, H, H, H),

        // Tees: Up
        '┴' => (L, N, L, L),
        '┵' => (L, N, H, L),
        '┶' => (L, N, L, H),
        '┷' => (L, N, H, H),
        '┸' => (H, N, L, L),
        '┹' => (H, N, H, L),
        '┺' => (H, N, L, H),
        '┻' => (H, N, H, H),

        // Crosses
        '┼' => (L, L, L, L),
        '┽' => (L, L, H, L),
        '┾' => (L, L, L, H),
        '┿' => (L, L, H, H),
        '╀' => (H, L, L, L),
        '╁' => (L, H, L, L),
        '╂' => (H, H, L, L),
        '╃' => (H, L, H, L),
        '╄' => (H, L, L, H),
        '╅' => (L, H, H, L),
        '╆' => (L, H, L, H),
        '╇' => (L, H, H, H),
        '╈' => (H, L, H, H),
        '╉' => (H, H, H, L),
        '╊' => (H, H, L, H),
        '╋' => (H, H, H, H),

        // Double & Mixed lines
        '═' => (N, N, D, D),
        '║' => (D, D, N, N),
        '╒' => (N, L, N, D),
        '╓' => (N, D, N, L),
        '╔' => (N, D, N, D),
        '╕' => (N, L, D, N),
        '╖' => (N, D, L, N),
        '╗' => (N, D, D, N),
        '╘' => (L, N, N, D),
        '╙' => (D, N, N, L),
        '╚' => (D, N, N, D),
        '╛' => (L, N, D, N),
        '╜' => (D, N, L, N),
        '╝' => (D, N, D, N),
        '╞' => (L, L, N, D),
        '╟' => (D, D, N, L),
        '╠' => (D, D, N, D),
        '╡' => (L, L, D, N),
        '╢' => (D, D, L, N),
        '╣' => (D, D, D, N),
        '╤' => (N, L, D, D),
        '╥' => (N, D, L, L),
        '╦' => (N, D, D, D),
        '╧' => (L, N, D, D),
        '╨' => (D, N, L, L),
        '╩' => (D, N, D, D),
        '╪' => (L, L, D, D),
        '╫' => (D, D, L, L),
        '╬' => (D, D, D, D),

        // Half lines
        '╴' => (N, N, L, N),
        '╵' => (L, N, N, N),
        '╶' => (N, N, N, L),
        '╷' => (N, L, N, N),
        '╸' => (N, N, H, N),
        '╹' => (H, N, N, N),
        '╺' => (N, N, N, H),
        '╻' => (N, H, N, N),
        '╼' => (N, N, L, H),
        '╽' => (L, H, N, N),
        '╾' => (N, N, H, L),
        '╿' => (H, L, N, N),

        _ => return None,
    };
    Some(arms)
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ArcCorner {
    DownRight, // ╭ or ╔ (top-left corner turning down and right)
    DownLeft,  // ╮ or ╗ (top-right corner turning down and left)
    UpRight,   // ╰ or ╚ (bottom-left corner turning up and right)
    UpLeft,    // ╯ or ╝ (bottom-right corner turning up and left)
}

#[inline(always)]
fn eval_line_sample(
    xc: f32,
    yc: f32,
    y: u32,
    x: u32,
    cx: f32,
    cy: f32,
    r: f32,
    is_arc: bool,
    is_h: bool,
    is_v: bool,
    y_h_start: u32,
    y_h_end: u32,
    x_v_start: u32,
    x_v_end: u32,
    solid_thresh: f32,
    aa_width: f32,
) -> u8 {
    if is_arc {
        let dist = ((xc - cx).hypot(yc - cy) - r).abs();
        if dist <= solid_thresh {
            255
        } else if dist < solid_thresh + aa_width {
            let cov = 1.0 - (dist - solid_thresh) / aa_width;
            (cov * 255.0).round().min(255.0) as u8
        } else {
            0
        }
    } else if is_h {
        if y >= y_h_start && y < y_h_end {
            255
        } else {
            0
        }
    } else if is_v {
        if x >= x_v_start && x < x_v_end {
            255
        } else {
            0
        }
    } else {
        0
    }
}

fn draw_smooth_arc(
    corner: ArcCorner,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) {
    if cell_w == 0 || cell_h == 0 || px >= fb.width || py >= fb.height {
        return;
    }

    let mid_x = px.saturating_add(cell_w / 2);
    let mid_y = py.saturating_add(cell_h / 2);
    let t_light = (cell_w / 10).max(1);
    let half_tl = t_light / 2;
    let x_s_light = mid_x.saturating_sub(half_tl);
    let y_s_light = mid_y.saturating_sub(half_tl);

    let x0 = x_s_light as f32 + (t_light as f32) / 2.0;
    let y0 = y_s_light as f32 + (t_light as f32) / 2.0;
    let half_w = (t_light as f32) / 2.0;
    let solid_thresh = half_w + 0.1;
    let aa_width = 0.4;

    let avail = (cell_w as f32 / 2.0).min(cell_h as f32 / 2.0);
    let r = (avail * 0.75).max(2.0);

    let (cx, cy) = match corner {
        ArcCorner::DownRight => (x0 + r, y0 + r),
        ArcCorner::DownLeft => (x0 - r, y0 + r),
        ArcCorner::UpRight => (x0 + r, y0 - r),
        ArcCorner::UpLeft => (x0 - r, y0 - r),
    };

    let max_x = px.saturating_add(cell_w).min(fb.width);
    let max_y = py.saturating_add(cell_h).min(fb.height);
    let stride = fb.stride;
    let pixels = fb.as_mut_slice();

    for y in py..max_y {
        let yc = y as f32 + 0.5;
        let row_offset = (y as usize) * stride;

        for x in px..max_x {
            let xc = x as f32 + 0.5;

            let (is_arc, is_h, is_v) = match corner {
                ArcCorner::DownRight => {
                    (xc < cx && yc < cy, xc >= cx && yc < cy, xc < cx && yc >= cy)
                }
                ArcCorner::DownLeft => {
                    (xc > cx && yc < cy, xc <= cx && yc < cy, xc > cx && yc >= cy)
                }
                ArcCorner::UpRight => {
                    (xc < cx && yc > cy, xc >= cx && yc > cy, xc < cx && yc <= cy)
                }
                ArcCorner::UpLeft => (xc > cx && yc > cy, xc <= cx && yc > cy, xc > cx && yc <= cy),
            };

            let alpha = eval_line_sample(
                xc,
                yc,
                y,
                x,
                cx,
                cy,
                r,
                is_arc,
                is_h,
                is_v,
                y_s_light,
                y_s_light.saturating_add(t_light),
                x_s_light,
                x_s_light.saturating_add(t_light),
                solid_thresh,
                aa_width,
            );

            if alpha == 255 {
                pixels[row_offset + (x as usize)] = fg;
            } else if alpha > 0 {
                let idx = row_offset + (x as usize);
                pixels[idx] = blend_alpha(pixels[idx], fg, alpha);
            }
        }
    }
}

fn draw_double_smooth_arc(
    corner: ArcCorner,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) {
    if cell_w == 0 || cell_h == 0 || px >= fb.width || py >= fb.height {
        return;
    }

    let mid_x = px.saturating_add(cell_w / 2);
    let mid_y = py.saturating_add(cell_h / 2);
    let t_light = (cell_w / 10).max(1);
    let half_tl = t_light / 2;

    let d_off_x = (cell_w / 5).max(t_light + 1);
    let d_off_y = (cell_h / 5).max(t_light + 1);

    let x_d_left = (mid_x.saturating_sub(d_off_x)).saturating_sub(half_tl);
    let x_d_right = (mid_x.saturating_add(d_off_x)).saturating_sub(half_tl);
    let y_d_top = (mid_y.saturating_sub(d_off_y)).saturating_sub(half_tl);
    let y_d_bot = (mid_y.saturating_add(d_off_y)).saturating_sub(half_tl);

    let xl = x_d_left as f32 + (t_light as f32) / 2.0;
    let xr = x_d_right as f32 + (t_light as f32) / 2.0;
    let yt = y_d_top as f32 + (t_light as f32) / 2.0;
    let yb = y_d_bot as f32 + (t_light as f32) / 2.0;
    let half_w = (t_light as f32) / 2.0;
    let solid_thresh = half_w + 0.1;
    let aa_width = 0.4;

    let r_out = ((cell_w as f32 / 2.5).min(cell_h as f32 / 3.0)).max(3.0);
    let r_in = (r_out - ((d_off_x + d_off_y) as f32) / 2.0).max(1.5);

    let (cx_o, cy_o, cx_i, cy_i, y_h_o, y_h_i, x_v_o, x_v_i) = match corner {
        ArcCorner::DownRight => (
            xl + r_out,
            yt + r_out,
            xr + r_in,
            yb + r_in,
            (y_d_top, y_d_top.saturating_add(t_light)),
            (y_d_bot, y_d_bot.saturating_add(t_light)),
            (x_d_left, x_d_left.saturating_add(t_light)),
            (x_d_right, x_d_right.saturating_add(t_light)),
        ),
        ArcCorner::DownLeft => (
            xr - r_out,
            yt + r_out,
            xl - r_in,
            yb + r_in,
            (y_d_top, y_d_top.saturating_add(t_light)),
            (y_d_bot, y_d_bot.saturating_add(t_light)),
            (x_d_right, x_d_right.saturating_add(t_light)),
            (x_d_left, x_d_left.saturating_add(t_light)),
        ),
        ArcCorner::UpRight => (
            xl + r_out,
            yb - r_out,
            xr + r_in,
            yt - r_in,
            (y_d_bot, y_d_bot.saturating_add(t_light)),
            (y_d_top, y_d_top.saturating_add(t_light)),
            (x_d_left, x_d_left.saturating_add(t_light)),
            (x_d_right, x_d_right.saturating_add(t_light)),
        ),
        ArcCorner::UpLeft => (
            xr - r_out,
            yb - r_out,
            xl - r_in,
            yt - r_in,
            (y_d_bot, y_d_bot.saturating_add(t_light)),
            (y_d_top, y_d_top.saturating_add(t_light)),
            (x_d_right, x_d_right.saturating_add(t_light)),
            (x_d_left, x_d_left.saturating_add(t_light)),
        ),
    };

    let max_x = px.saturating_add(cell_w).min(fb.width);
    let max_y = py.saturating_add(cell_h).min(fb.height);
    let stride = fb.stride;
    let pixels = fb.as_mut_slice();

    for y in py..max_y {
        let yc = y as f32 + 0.5;
        let row_offset = (y as usize) * stride;

        for x in px..max_x {
            let xc = x as f32 + 0.5;

            let (arc_o, h_o, v_o) = match corner {
                ArcCorner::DownRight => (
                    xc < cx_o && yc < cy_o,
                    xc >= cx_o && yc < cy_o,
                    xc < cx_o && yc >= cy_o,
                ),
                ArcCorner::DownLeft => (
                    xc > cx_o && yc < cy_o,
                    xc <= cx_o && yc < cy_o,
                    xc > cx_o && yc >= cy_o,
                ),
                ArcCorner::UpRight => (
                    xc < cx_o && yc > cy_o,
                    xc >= cx_o && yc > cy_o,
                    xc < cx_o && yc <= cy_o,
                ),
                ArcCorner::UpLeft => (
                    xc > cx_o && yc > cy_o,
                    xc <= cx_o && yc > cy_o,
                    xc > cx_o && yc <= cy_o,
                ),
            };

            let (arc_i, h_i, v_i) = match corner {
                ArcCorner::DownRight => (
                    xc < cx_i && yc < cy_i,
                    xc >= cx_i && yc < cy_i,
                    xc < cx_i && yc >= cy_i,
                ),
                ArcCorner::DownLeft => (
                    xc > cx_i && yc < cy_i,
                    xc <= cx_i && yc < cy_i,
                    xc > cx_i && yc >= cy_i,
                ),
                ArcCorner::UpRight => (
                    xc < cx_i && yc > cy_i,
                    xc >= cx_i && yc > cy_i,
                    xc < cx_i && yc <= cy_i,
                ),
                ArcCorner::UpLeft => (
                    xc > cx_i && yc > cy_i,
                    xc <= cx_i && yc > cy_i,
                    xc > cx_i && yc <= cy_i,
                ),
            };

            let a_o = eval_line_sample(
                xc,
                yc,
                y,
                x,
                cx_o,
                cy_o,
                r_out,
                arc_o,
                h_o,
                v_o,
                y_h_o.0,
                y_h_o.1,
                x_v_o.0,
                x_v_o.1,
                solid_thresh,
                aa_width,
            );

            let a_i = eval_line_sample(
                xc,
                yc,
                y,
                x,
                cx_i,
                cy_i,
                r_in,
                arc_i,
                h_i,
                v_i,
                y_h_i.0,
                y_h_i.1,
                x_v_i.0,
                x_v_i.1,
                solid_thresh,
                aa_width,
            );

            let alpha = a_o.max(a_i);

            if alpha == 255 {
                pixels[row_offset + (x as usize)] = fg;
            } else if alpha > 0 {
                let idx = row_offset + (x as usize);
                pixels[idx] = blend_alpha(pixels[idx], fg, alpha);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_box_arms(
    up: LineStyle,
    down: LineStyle,
    left: LineStyle,
    right: LineStyle,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) {
    let mid_x = px.saturating_add(cell_w / 2);
    let mid_y = py.saturating_add(cell_h / 2);

    let t_light = (cell_w / 10).max(1);
    let t_heavy = if cell_w <= t_light {
        cell_w
    } else {
        (t_light * 2).clamp(t_light + 1, cell_w)
    };

    let half_tl = t_light / 2;
    let half_th = t_heavy / 2;

    let y_s_light = mid_y.saturating_sub(half_tl);
    let x_s_light = mid_x.saturating_sub(half_tl);
    let y_s_heavy = mid_y.saturating_sub(half_th);
    let x_s_heavy = mid_x.saturating_sub(half_th);

    let cell_right = px.saturating_add(cell_w);
    let cell_bottom = py.saturating_add(cell_h);

    let has_double = up == LineStyle::Double
        || down == LineStyle::Double
        || left == LineStyle::Double
        || right == LineStyle::Double;

    if has_double {
        let d_off_x = (cell_w / 5).max(t_light + 1);
        let d_off_y = (cell_h / 5).max(t_light + 1);

        let y_d_top = (mid_y.saturating_sub(d_off_y)).saturating_sub(half_tl);
        let y_d_bot = (mid_y.saturating_add(d_off_y)).saturating_sub(half_tl);
        let x_d_left = (mid_x.saturating_sub(d_off_x)).saturating_sub(half_tl);
        let x_d_right = (mid_x.saturating_add(d_off_x)).saturating_sub(half_tl);

        match (up, down, left, right) {
            // Pure double
            (LineStyle::None, LineStyle::None, LineStyle::Double, LineStyle::Double) => {
                // ═
                fb.fill_span(px, y_d_top, cell_w, t_light, fg);
                fb.fill_span(px, y_d_bot, cell_w, t_light, fg);
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::None, LineStyle::None) => {
                // ║
                fb.fill_span(x_d_left, py, t_light, cell_h, fg);
                fb.fill_span(x_d_right, py, t_light, cell_h, fg);
            }
            (LineStyle::None, LineStyle::Double, LineStyle::None, LineStyle::Double) => {
                // ╔
                draw_double_smooth_arc(ArcCorner::DownRight, px, py, cell_w, cell_h, fg, fb);
            }
            (LineStyle::None, LineStyle::Double, LineStyle::Double, LineStyle::None) => {
                // ╗
                draw_double_smooth_arc(ArcCorner::DownLeft, px, py, cell_w, cell_h, fg, fb);
            }
            (LineStyle::Double, LineStyle::None, LineStyle::None, LineStyle::Double) => {
                // ╚
                draw_double_smooth_arc(ArcCorner::UpRight, px, py, cell_w, cell_h, fg, fb);
            }
            (LineStyle::Double, LineStyle::None, LineStyle::Double, LineStyle::None) => {
                // ╝
                draw_double_smooth_arc(ArcCorner::UpLeft, px, py, cell_w, cell_h, fg, fb);
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::None, LineStyle::Double) => {
                // ╠
                fb.fill_span(x_d_left, py, t_light, cell_h, fg);
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_top,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::Double, LineStyle::None) => {
                // ╣
                fb.fill_span(x_d_right, py, t_light, cell_h, fg);
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Double, LineStyle::Double, LineStyle::Double) => {
                // ╦
                fb.fill_span(px, y_d_top, cell_w, t_light, fg);
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::None, LineStyle::Double, LineStyle::Double) => {
                // ╩
                fb.fill_span(px, y_d_bot, cell_w, t_light, fg);
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_top,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::Double, LineStyle::Double) => {
                // ╬ - Open double cross junction (corridors pass through without blocking '#')
                // Top-left
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                // Top-right
                fb.fill_span(
                    x_d_right,
                    y_d_top,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                // Bottom-left
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
                // Bottom-right
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
            }

            // Mixed single and double
            (LineStyle::None, LineStyle::Light, LineStyle::None, LineStyle::Double) => {
                // ╒
                fb.fill_span(
                    x_s_light,
                    y_d_top,
                    t_light,
                    cell_bottom.saturating_sub(y_d_top),
                    fg,
                );
                fb.fill_span(
                    x_s_light,
                    y_d_top,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_s_light,
                    y_d_bot,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Double, LineStyle::None, LineStyle::Light) => {
                // ╓
                fb.fill_span(
                    x_d_left,
                    y_s_light,
                    cell_right.saturating_sub(x_d_left),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Light, LineStyle::Double, LineStyle::None) => {
                // ╕
                fb.fill_span(
                    x_s_light,
                    y_d_top,
                    t_light,
                    cell_bottom.saturating_sub(y_d_top),
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Double, LineStyle::Light, LineStyle::None) => {
                // ╖
                fb.fill_span(
                    px,
                    y_s_light,
                    (x_d_right.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::None, LineStyle::None, LineStyle::Double) => {
                // ╘
                fb.fill_span(
                    x_s_light,
                    py,
                    t_light,
                    (y_d_bot.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_s_light,
                    y_d_top,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_s_light,
                    y_d_bot,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::None, LineStyle::None, LineStyle::Light) => {
                // ╙
                fb.fill_span(
                    x_d_left,
                    y_s_light,
                    cell_right.saturating_sub(x_d_left),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::None, LineStyle::Double, LineStyle::None) => {
                // ╛
                fb.fill_span(
                    x_s_light,
                    py,
                    t_light,
                    (y_d_bot.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::None, LineStyle::Light, LineStyle::None) => {
                // ╜
                fb.fill_span(
                    px,
                    y_s_light,
                    (x_d_right.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::Light, LineStyle::None, LineStyle::Double) => {
                // ╞
                fb.fill_span(x_s_light, py, t_light, cell_h, fg);
                fb.fill_span(
                    x_s_light,
                    y_d_top,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    x_s_light,
                    y_d_bot,
                    cell_right.saturating_sub(x_s_light),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::None, LineStyle::Light) => {
                // ╟
                fb.fill_span(x_d_left, py, t_light, cell_h, fg);
                fb.fill_span(x_d_right, py, t_light, cell_h, fg);
                fb.fill_span(
                    x_d_right,
                    y_s_light,
                    cell_right.saturating_sub(x_d_right),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::Light, LineStyle::Double, LineStyle::None) => {
                // ╡
                fb.fill_span(x_s_light, py, t_light, cell_h, fg);
                fb.fill_span(
                    px,
                    y_d_top,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
                fb.fill_span(
                    px,
                    y_d_bot,
                    (x_s_light.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::Light, LineStyle::None) => {
                // ╢
                fb.fill_span(x_d_left, py, t_light, cell_h, fg);
                fb.fill_span(x_d_right, py, t_light, cell_h, fg);
                fb.fill_span(
                    px,
                    y_s_light,
                    (x_d_left.saturating_add(t_light)).saturating_sub(px),
                    t_light,
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Light, LineStyle::Double, LineStyle::Double) => {
                // ╤
                fb.fill_span(px, y_d_top, cell_w, t_light, fg);
                fb.fill_span(px, y_d_bot, cell_w, t_light, fg);
                fb.fill_span(
                    x_s_light,
                    y_d_bot,
                    t_light,
                    cell_bottom.saturating_sub(y_d_bot),
                    fg,
                );
            }
            (LineStyle::None, LineStyle::Double, LineStyle::Light, LineStyle::Light) => {
                // ╥
                fb.fill_span(px, y_s_light, cell_w, t_light, fg);
                fb.fill_span(
                    x_d_left,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    y_s_light,
                    t_light,
                    cell_bottom.saturating_sub(y_s_light),
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::None, LineStyle::Double, LineStyle::Double) => {
                // ╧
                fb.fill_span(px, y_d_top, cell_w, t_light, fg);
                fb.fill_span(px, y_d_bot, cell_w, t_light, fg);
                fb.fill_span(
                    x_s_light,
                    py,
                    t_light,
                    (y_d_top.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
            }
            (LineStyle::Double, LineStyle::None, LineStyle::Light, LineStyle::Light) => {
                // ╨
                fb.fill_span(px, y_s_light, cell_w, t_light, fg);
                fb.fill_span(
                    x_d_left,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
                fb.fill_span(
                    x_d_right,
                    py,
                    t_light,
                    (y_s_light.saturating_add(t_light)).saturating_sub(py),
                    fg,
                );
            }
            (LineStyle::Light, LineStyle::Light, LineStyle::Double, LineStyle::Double) => {
                // ╪
                fb.fill_span(px, y_d_top, cell_w, t_light, fg);
                fb.fill_span(px, y_d_bot, cell_w, t_light, fg);
                fb.fill_span(x_s_light, py, t_light, cell_h, fg);
            }
            (LineStyle::Double, LineStyle::Double, LineStyle::Light, LineStyle::Light) => {
                // ╫
                fb.fill_span(px, y_s_light, cell_w, t_light, fg);
                fb.fill_span(x_d_left, py, t_light, cell_h, fg);
                fb.fill_span(x_d_right, py, t_light, cell_h, fg);
            }
            _ => {}
        }
        return;
    }

    // Fast-path: straight horizontal and vertical lines (spans full cell in 1 fill_span call)
    match (up, down, left, right) {
        (LineStyle::None, LineStyle::None, LineStyle::Heavy, LineStyle::Heavy) => {
            fb.fill_span(px, y_s_heavy, cell_w, t_heavy, fg);
            return;
        }
        (LineStyle::None, LineStyle::None, LineStyle::Light, LineStyle::Light) => {
            fb.fill_span(px, y_s_light, cell_w, t_light, fg);
            return;
        }
        (LineStyle::Heavy, LineStyle::Heavy, LineStyle::None, LineStyle::None) => {
            fb.fill_span(x_s_heavy, py, t_heavy, cell_h, fg);
            return;
        }
        (LineStyle::Light, LineStyle::Light, LineStyle::None, LineStyle::None) => {
            fb.fill_span(x_s_light, py, t_light, cell_h, fg);
            return;
        }
        _ => {}
    }

    // Single / Heavy lines
    let has_v = up != LineStyle::None || down != LineStyle::None;
    let has_h = left != LineStyle::None || right != LineStyle::None;

    let (v_x_start, v_x_end) = match (up, down) {
        (LineStyle::Heavy, _) | (_, LineStyle::Heavy) => (x_s_heavy, x_s_heavy.saturating_add(t_heavy)),
        (LineStyle::Light, _) | (_, LineStyle::Light) => (x_s_light, x_s_light.saturating_add(t_light)),
        _ => (mid_x, mid_x),
    };

    let (h_y_start, h_y_end) = match (left, right) {
        (LineStyle::Heavy, _) | (_, LineStyle::Heavy) => (y_s_heavy, y_s_heavy.saturating_add(t_heavy)),
        (LineStyle::Light, _) | (_, LineStyle::Light) => (y_s_light, y_s_light.saturating_add(t_light)),
        _ => (mid_y, mid_y),
    };

    // Up arm
    match up {
        LineStyle::Light => {
            let y_end = if has_h { h_y_end } else { mid_y };
            fb.fill_span(x_s_light, py, t_light, y_end.saturating_sub(py), fg);
        }
        LineStyle::Heavy => {
            let y_end = if has_h { h_y_end } else { mid_y };
            fb.fill_span(x_s_heavy, py, t_heavy, y_end.saturating_sub(py), fg);
        }
        _ => {}
    }

    // Down arm
    match down {
        LineStyle::Light => {
            let y_start = if has_h { h_y_start } else { mid_y };
            fb.fill_span(
                x_s_light,
                y_start,
                t_light,
                cell_bottom.saturating_sub(y_start),
                fg,
            );
        }
        LineStyle::Heavy => {
            let y_start = if has_h { h_y_start } else { mid_y };
            fb.fill_span(
                x_s_heavy,
                y_start,
                t_heavy,
                cell_bottom.saturating_sub(y_start),
                fg,
            );
        }
        _ => {}
    }

    // Left arm
    match left {
        LineStyle::Light => {
            let x_end = if has_v { v_x_end } else { mid_x };
            fb.fill_span(px, y_s_light, x_end.saturating_sub(px), t_light, fg);
        }
        LineStyle::Heavy => {
            let x_end = if has_v { v_x_end } else { mid_x };
            fb.fill_span(px, y_s_heavy, x_end.saturating_sub(px), t_heavy, fg);
        }
        _ => {}
    }

    // Right arm
    match right {
        LineStyle::Light => {
            let x_start = if has_v { v_x_start } else { mid_x };
            fb.fill_span(
                x_start,
                y_s_light,
                cell_right.saturating_sub(x_start),
                t_light,
                fg,
            );
        }
        LineStyle::Heavy => {
            let x_start = if has_v { v_x_start } else { mid_x };
            fb.fill_span(
                x_start,
                y_s_heavy,
                cell_right.saturating_sub(x_start),
                t_heavy,
                fg,
            );
        }
        _ => {}
    }
}

fn render_box_drawing(
    c: char,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) -> bool {
    if let Some((up, down, left, right)) = get_box_drawing_arms(c) {
        draw_box_arms(up, down, left, right, px, py, cell_w, cell_h, fg, fb);
        return true;
    }

    let mid_x = px.saturating_add(cell_w / 2);
    let mid_y = py.saturating_add(cell_h / 2);
    let t_light = (cell_w / 10).max(1);
    let t_heavy = if cell_w <= t_light {
        cell_w
    } else {
        (t_light * 2).clamp(t_light + 1, cell_w)
    };
    let half_tl = t_light / 2;
    let y_s_light = mid_y.saturating_sub(half_tl);
    let x_s_light = mid_x.saturating_sub(half_tl);

    match c {
        // Rounded corners
        '╭' => {
            draw_smooth_arc(ArcCorner::DownRight, px, py, cell_w, cell_h, fg, fb);
            true
        }
        '╮' => {
            draw_smooth_arc(ArcCorner::DownLeft, px, py, cell_w, cell_h, fg, fb);
            true
        }
        '╯' => {
            draw_smooth_arc(ArcCorner::UpLeft, px, py, cell_w, cell_h, fg, fb);
            true
        }
        '╰' => {
            draw_smooth_arc(ArcCorner::UpRight, px, py, cell_w, cell_h, fg, fb);
            true
        }

        // Diagonals
        '╱' => {
            draw_diagonal_line(px, py, cell_w, cell_h, t_light, DiagonalType::Slash, fg, fb);
            true
        }
        '╲' => {
            draw_diagonal_line(
                px,
                py,
                cell_w,
                cell_h,
                t_light,
                DiagonalType::Backslash,
                fg,
                fb,
            );
            true
        }
        '╳' => {
            draw_diagonal_line(px, py, cell_w, cell_h, t_light, DiagonalType::Cross, fg, fb);
            true
        }

        // Dashes: Horizontal
        '┄' | '┅' => {
            let t = if c == '┄' { t_light } else { t_heavy };
            let y = if c == '┄' {
                y_s_light
            } else {
                mid_y.saturating_sub(t / 2)
            };
            let dash_w = (cell_w / 5).max(1);
            fb.fill_span(px, y, dash_w, t, fg);
            fb.fill_span(px.saturating_add((cell_w.saturating_sub(dash_w)) / 2), y, dash_w, t, fg);
            fb.fill_span(px.saturating_add(cell_w.saturating_sub(dash_w)), y, dash_w, t, fg);
            true
        }
        '┈' | '┉' => {
            let t = if c == '┈' { t_light } else { t_heavy };
            let y = if c == '┈' {
                y_s_light
            } else {
                mid_y.saturating_sub(t / 2)
            };
            let dash_w = (cell_w / 7).max(1);
            for k in 0..4 {
                let dx = px.saturating_add((k * cell_w.saturating_sub(dash_w)) / 3);
                fb.fill_span(dx, y, dash_w, t, fg);
            }
            true
        }
        '╌' | '╍' => {
            let t = if c == '╌' { t_light } else { t_heavy };
            let y = if c == '╌' {
                y_s_light
            } else {
                mid_y.saturating_sub(t / 2)
            };
            let dash_w = (cell_w / 3).max(1);
            fb.fill_span(px, y, dash_w, t, fg);
            fb.fill_span(px.saturating_add(cell_w.saturating_sub(dash_w)), y, dash_w, t, fg);
            true
        }

        // Dashes: Vertical
        '┆' | '┇' => {
            let t = if c == '┆' { t_light } else { t_heavy };
            let x = if c == '┆' {
                x_s_light
            } else {
                mid_x.saturating_sub(t / 2)
            };
            let dash_h = (cell_h / 5).max(1);
            fb.fill_span(x, py, t, dash_h, fg);
            fb.fill_span(x, py.saturating_add((cell_h.saturating_sub(dash_h)) / 2), t, dash_h, fg);
            fb.fill_span(x, py.saturating_add(cell_h.saturating_sub(dash_h)), t, dash_h, fg);
            true
        }
        '┊' | '┋' => {
            let t = if c == '┊' { t_light } else { t_heavy };
            let x = if c == '┊' {
                x_s_light
            } else {
                mid_x.saturating_sub(t / 2)
            };
            let dash_h = (cell_h / 7).max(1);
            for k in 0..4 {
                let dy = py.saturating_add((k * cell_h.saturating_sub(dash_h)) / 3);
                fb.fill_span(x, dy, t, dash_h, fg);
            }
            true
        }
        '╎' | '╏' => {
            let t = if c == '╎' { t_light } else { t_heavy };
            let x = if c == '╎' {
                x_s_light
            } else {
                mid_x.saturating_sub(t / 2)
            };
            let dash_h = (cell_h / 3).max(1);
            fb.fill_span(x, py, t, dash_h, fg);
            fb.fill_span(x, py.saturating_add(cell_h.saturating_sub(dash_h)), t, dash_h, fg);
            true
        }

        _ => false,
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum DiagonalType {
    Slash,     // '╱'
    Backslash, // '╲'
    Cross,     // '╳'
}

#[inline(always)]
fn draw_diagonal_line(
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    t_light: u32,
    diag_type: DiagonalType,
    fg: u32,
    fb: &mut Framebuffer,
) {
    if cell_w == 0 || cell_h == 0 {
        return;
    }
    if cell_w == 1 {
        fb.fill_span(px, py, 1, cell_h, fg);
        return;
    }
    if cell_h == 1 {
        fb.fill_span(px, py, cell_w, 1, fg);
        return;
    }

    let w = cell_w as f32;
    let h = cell_h as f32;
    let len = w.hypot(h);
    if len <= 0.0 {
        return;
    }
    let inv_len = 1.0 / len;

    // Stroke width scales smoothly with cell dimensions/zoom
    let stroke_w = (t_light as f32).max(1.0) * 1.5;
    let radius = stroke_w / 2.0;

    // Extend horizontal reach at cell boundaries so adjacent diagonal characters
    // connect seamlessly with full anti-aliased stroke thickness across rows without a gap.
    let x_extend = ((radius + 0.5) * len / h).ceil() as u32;
    let min_x = px.saturating_sub(x_extend);
    let max_x = px
        .saturating_add(cell_w)
        .saturating_add(x_extend)
        .min(fb.width);
    let max_y = py.saturating_add(cell_h).min(fb.height);
    let stride = fb.stride;
    let pixels = fb.as_mut_slice();

    for y in py..max_y {
        let dy = y - py;
        let y_rel = dy as f32 + 0.5;
        let row_offset = (y as usize) * stride;

        for x in min_x..max_x {
            let dx = x as f32 - px as f32;
            let x_rel = dx + 0.5;

            let dist = match diag_type {
                DiagonalType::Slash => (h * x_rel + w * y_rel - w * h).abs() * inv_len,
                DiagonalType::Backslash => (h * x_rel - w * y_rel).abs() * inv_len,
                DiagonalType::Cross => {
                    let d1 = (h * x_rel + w * y_rel - w * h).abs() * inv_len;
                    let d2 = (h * x_rel - w * y_rel).abs() * inv_len;
                    d1.min(d2)
                }
            };

            if dist < radius + 0.5 {
                let cov = (radius + 0.5 - dist).min(1.0);
                let alpha = (cov * 255.0).round() as u8;
                if alpha > 0 {
                    let idx = row_offset + (x as usize);
                    pixels[idx] = blend_alpha(pixels[idx], fg, alpha);
                }
            }
        }
    }
}

#[inline(always)]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let ab_len_sq = abx * abx + aby * aby;
    if ab_len_sq <= f32::EPSILON {
        return (px - ax).hypot(py - ay);
    }
    let t = (((px - ax) * abx + (py - ay) * aby) / ab_len_sq).clamp(0.0, 1.0);
    let cx = ax + abx * t;
    let cy = ay + aby * t;
    (px - cx).hypot(py - cy)
}

/// Direct CPU rasterization for Powerline separator glyphs (U+E0B0 ..= U+E0BF).
/// Renders strictly within `[px, px + cell_w) x [py, py + cell_h)` so end caps match
/// exact cell height and join flush against adjacent background-colored blocks.
fn render_powerline(
    c: char,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    fg: u32,
    fb: &mut Framebuffer,
) -> bool {
    if px >= fb.width || py >= fb.height || cell_w == 0 || cell_h == 0 {
        return true;
    }
    let max_w = cell_w.min(fb.width.saturating_sub(px));
    let max_h = cell_h.min(fb.height.saturating_sub(py));
    if max_w == 0 || max_h == 0 {
        return true;
    }

    let w = cell_w as f32;
    let h = cell_h as f32;
    let mid_y = h * 0.5;
    let stride = fb.stride;
    let pixels = fb.as_mut_slice();

    let stroke_w = ((cell_w / 10).max(1) as f32 * 1.15).max(1.0);
    let radius = stroke_w * 0.5;

    match c {
        // Filled linear triangles with 4-row analytic horizontal coverage
        '\u{e0b0}' | '\u{e0b2}' | '\u{e0b8}' | '\u{e0ba}' | '\u{e0bc}' | '\u{e0be}' => {
            let from_right = matches!(c, '\u{e0b2}' | '\u{e0ba}' | '\u{e0be}');
            for dy in 0..max_h {
                let row_offset = ((py + dy) as usize) * stride;
                let dy_f = dy as f32;
                for dx in 0..max_w {
                    let dx_f = dx as f32;
                    let mut cov_sum = 0.0f32;
                    for s in 0..4 {
                        let y_s = dy_f + (s as f32 + 0.5) * 0.25;
                        let x_edge = match c {
                            //  right filled triangle: (0,0) -> (w,h/2) -> (0,h)
                            '\u{e0b0}' => w * (1.0 - (y_s - mid_y).abs() / mid_y),
                            //  left filled triangle: (w,0) -> (0,h/2) -> (w,h)
                            '\u{e0b2}' => w * ((y_s - mid_y).abs() / mid_y),
                            //  lower-left triangle: (0,0) -> (w,h) -> (0,h)
                            '\u{e0b8}' => w * (y_s / h),
                            //  lower-right triangle: (w,0) -> (0,h) -> (w,h)
                            '\u{e0ba}' => w * (1.0 - y_s / h),
                            //  upper-left triangle: (0,0) -> (w,0) -> (0,h)
                            '\u{e0bc}' => w * (1.0 - y_s / h),
                            //  upper-right triangle: (0,0) -> (w,0) -> (w,h)
                            '\u{e0be}' => w * (y_s / h),
                            _ => 0.0,
                        };
                        let seg = if from_right {
                            ((dx_f + 1.0) - x_edge).clamp(0.0, 1.0)
                        } else {
                            (x_edge - dx_f).clamp(0.0, 1.0)
                        };
                        cov_sum += seg;
                    }
                    let alpha = (cov_sum * 0.25 * 255.0).round() as u8;
                    if alpha > 0 {
                        let idx = row_offset + ((px + dx) as usize);
                        pixels[idx] = if alpha == 255 {
                            fg
                        } else {
                            blend_alpha(pixels[idx], fg, alpha)
                        };
                    }
                }
            }
            true
        }

        // Filled rounded half-circle caps:  (U+E0B4 right cap),  (U+E0B6 left cap)
        '\u{e0b4}' | '\u{e0b6}' => {
            let cx = if c == '\u{e0b4}' { 0.0 } else { w };
            let inv_rx = 1.0 / w;
            let inv_ry = 1.0 / mid_y;
            for dy in 0..max_h {
                let row_offset = ((py + dy) as usize) * stride;
                let dy_f = dy as f32;
                for dx in 0..max_w {
                    let dx_f = dx as f32;
                    let mut inside = 0u32;
                    for sy in 0..4 {
                        let y_s = dy_f + (sy as f32 + 0.5) * 0.25;
                        let ny = (y_s - mid_y) * inv_ry;
                        let ny2 = ny * ny;
                        for sx in 0..4 {
                            let x_s = dx_f + (sx as f32 + 0.5) * 0.25;
                            let nx = (x_s - cx) * inv_rx;
                            if nx * nx + ny2 <= 1.0 {
                                inside += 1;
                            }
                        }
                    }
                    if inside > 0 {
                        let alpha = ((inside as f32 / 16.0) * 255.0).round() as u8;
                        let idx = row_offset + ((px + dx) as usize);
                        pixels[idx] = if alpha == 255 {
                            fg
                        } else {
                            blend_alpha(pixels[idx], fg, alpha)
                        };
                    }
                }
            }
            true
        }

        // Thin half-circle dividers:  (U+E0B5 right),  (U+E0B7 left)
        '\u{e0b5}' | '\u{e0b7}' => {
            let cx = if c == '\u{e0b5}' { 0.0 } else { w };
            let rx = (w - radius).max(0.5);
            let ry = (mid_y - radius).max(0.5);
            let inv_rx = 1.0 / rx;
            let inv_ry = 1.0 / ry;
            for dy in 0..max_h {
                let row_offset = ((py + dy) as usize) * stride;
                let y_rel = dy as f32 + 0.5;
                let ny = (y_rel - mid_y) * inv_ry;
                for dx in 0..max_w {
                    let x_rel = dx as f32 + 0.5;
                    let nx = (x_rel - cx) * inv_rx;
                    let f = nx * nx + ny * ny - 1.0;
                    let gx = 2.0 * nx * inv_rx;
                    let gy = 2.0 * ny * inv_ry;
                    let glen = gx.hypot(gy);
                    let dist = if glen > 1e-5 {
                        f.abs() / glen
                    } else {
                        rx.min(ry)
                    };
                    if dist < radius + 0.5 {
                        let cov = (radius + 0.5 - dist).min(1.0);
                        let alpha = (cov * 255.0).round() as u8;
                        if alpha > 0 {
                            let idx = row_offset + ((px + dx) as usize);
                            pixels[idx] = if alpha == 255 {
                                fg
                            } else {
                                blend_alpha(pixels[idx], fg, alpha)
                            };
                        }
                    }
                }
            }
            true
        }

        // Thin chevron & diagonal dividers (strictly clipped to cell bounds)
        '\u{e0b1}' | '\u{e0b3}' | '\u{e0b9}' | '\u{e0bb}' | '\u{e0bd}' | '\u{e0bf}' => {
            for dy in 0..max_h {
                let row_offset = ((py + dy) as usize) * stride;
                let y_rel = dy as f32 + 0.5;
                for dx in 0..max_w {
                    let x_rel = dx as f32 + 0.5;
                    let dist = match c {
                        //  right thin chevron
                        '\u{e0b1}' => {
                            let d1 = dist_to_segment(x_rel, y_rel, 0.0, 0.0, w, mid_y);
                            let d2 = dist_to_segment(x_rel, y_rel, w, mid_y, 0.0, h);
                            d1.min(d2)
                        }
                        //  left thin chevron
                        '\u{e0b3}' => {
                            let d1 = dist_to_segment(x_rel, y_rel, w, 0.0, 0.0, mid_y);
                            let d2 = dist_to_segment(x_rel, y_rel, 0.0, mid_y, w, h);
                            d1.min(d2)
                        }
                        //  /  backslash thin diagonal
                        '\u{e0b9}' | '\u{e0bf}' => dist_to_segment(x_rel, y_rel, 0.0, 0.0, w, h),
                        //  /  slash thin diagonal
                        '\u{e0bb}' | '\u{e0bd}' => dist_to_segment(x_rel, y_rel, 0.0, h, w, 0.0),
                        _ => f32::INFINITY,
                    };
                    if dist < radius + 0.5 {
                        let cov = (radius + 0.5 - dist).min(1.0);
                        let alpha = (cov * 255.0).round() as u8;
                        if alpha > 0 {
                            let idx = row_offset + ((px + dx) as usize);
                            pixels[idx] = if alpha == 255 {
                                fg
                            } else {
                                blend_alpha(pixels[idx], fg, alpha)
                            };
                        }
                    }
                }
            }
            true
        }

        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_all_double_line_table_chars() {
        let mut fb = Framebuffer::new(50, 50);
        let double_chars = [
            '═', '║', '╔', '╗', '╚', '╝', '╠', '╣', '╦', '╩', '╬', '╒', '╓', '╕', '╖', '╘', '╙',
            '╛', '╜', '╞', '╟', '╡', '╢', '╤', '╥', '╧', '╨', '╪', '╫',
        ];

        for &c in &double_chars {
            fb.clear(0);
            let handled = try_render_primitive(c, 5, 5, 10, 20, 0xFFFFFFFF, &mut fb);
            assert!(handled, "Character {} should be handled as primitive", c);
            assert!(
                fb.pixels.contains(&0xFFFFFFFF),
                "Character {} must draw pixels",
                c
            );
        }
    }

    #[test]
    fn test_render_double_cross_open_junction() {
        let cell_w = 20;
        let cell_h = 30;
        let mut fb = Framebuffer::new(cell_w, cell_h);
        fb.clear(0);
        let handled = try_render_primitive('╬', 0, 0, cell_w, cell_h, 0xFFFFFFFF, &mut fb);
        assert!(handled);

        // Center junction between double arms must not be filled (corridor open)
        let mid_x = cell_w / 2;
        let mid_y = cell_h / 2;
        let center_pixel = fb.pixels[(mid_y * cell_w + mid_x) as usize];
        assert_eq!(
            center_pixel, 0,
            "Center crossroad of ╬ must be open and not blocked by hashtag grid"
        );
    }

    #[test]
    fn test_render_quadrant_blocks() {
        let mut fb = Framebuffer::new(50, 50);
        let quadrants = ['▖', '▗', '▘', '▙', '▚', '▛', '▜', '▝', '▞', '▟'];

        for &c in &quadrants {
            fb.clear(0);
            let handled = try_render_primitive(c, 0, 0, 10, 10, 0xFF00FF00, &mut fb);
            assert!(handled, "Quadrant {} should be handled", c);
            assert!(fb.pixels.contains(&0xFF00FF00));
        }
    }

    #[test]
    fn test_render_rounded_and_diagonals() {
        let mut fb = Framebuffer::new(50, 50);
        let special_box = [
            '╭', '╮', '╯', '╰', '╱', '╲', '╳', '┄', '┆', '┈', '┊', '╌', '╎',
        ];

        for &c in &special_box {
            fb.clear(0);
            let handled = try_render_primitive(c, 2, 2, 12, 24, 0xFFFFFF00, &mut fb);
            assert!(handled, "Special box char {} should be handled", c);
            assert!(fb.pixels.contains(&0xFFFFFF00));
        }
    }

    #[test]
    fn test_diagonal_lines_continuity_and_connectivity() {
        let px = 5;
        let py = 5;
        let cell_w = 10;
        let cell_h = 24;
        let fg = 0xFF00FF00;
        let mut fb = Framebuffer::new(30, 40);

        for &c in &['╱', '╲', '╳'] {
            fb.clear(0);
            let handled = try_render_primitive(c, px, py, cell_w, cell_h, fg, &mut fb);
            assert!(handled, "Character {} must be handled", c);
            assert!(
                fb.pixels.contains(&fg),
                "Character {} must render full-color pixels",
                c
            );

            // 1. Every row within [py, py + cell_h) must have rendered pixels (no gaps / dotted appearance)
            for y in py..(py + cell_h) {
                let row_has_pixel = (px..(px + cell_w))
                    .any(|x| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                assert!(
                    row_has_pixel,
                    "Character {} has empty row at y={}, causing dotted line appearance",
                    c, y
                );
            }

            // 2. Every column within [px, px + cell_w) must have rendered pixels
            for x in px..(px + cell_w) {
                let col_has_pixel = (py..(py + cell_h))
                    .any(|y| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                assert!(
                    col_has_pixel,
                    "Character {} has empty col at x={}, causing gap",
                    c, x
                );
            }

            // 3. Pixels must strictly stay within vertical cell bounds [py, py + cell_h)
            // and within the continuous anti-aliased horizontal extent [px - x_extend, px + cell_w + x_extend)
            let stroke_w = (cell_w / 10).max(1) as f32 * 1.5;
            let radius = stroke_w / 2.0;
            let x_extend = ((radius + 0.5) * (cell_w as f32).hypot(cell_h as f32) / (cell_h as f32))
                .ceil() as u32;
            for y in 0..fb.height {
                for x in 0..fb.width {
                    let pixel = fb.pixels[(y as usize) * fb.stride + (x as usize)];
                    if pixel != 0 {
                        assert!(
                            y >= py && y < py + cell_h,
                            "Character {} drew pixel outside cell vertical bounds at ({}, {})",
                            c,
                            x,
                            y
                        );
                        assert!(
                            x >= px.saturating_sub(x_extend) && x < px + cell_w + x_extend,
                            "Character {} drew pixel outside cell horizontal extent at ({}, {})",
                            c,
                            x,
                            y
                        );
                    }
                }
            }

            // 4. Consecutive rows must be 8-connected (adjacent horizontally, vertically, or diagonally)
            if c == '╱' || c == '╲' {
                let mut prev_min_x: Option<u32> = None;
                let mut prev_max_x: Option<u32> = None;
                for y in py..(py + cell_h) {
                    let xs: Vec<u32> = (px..(px + cell_w))
                        .filter(|&x| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0)
                        .collect();
                    assert!(!xs.is_empty());
                    let min_x = *xs.first().unwrap();
                    let max_x = *xs.last().unwrap();
                    if let (Some(p_min), Some(p_max)) = (prev_min_x, prev_max_x) {
                        let connected = min_x <= p_max + 1 && p_min <= max_x + 1;
                        assert!(
                            connected,
                            "Character {} has disconnected step between row {} and {}: [{}, {}] vs [{}, {}]",
                            c,
                            y - 1,
                            y,
                            p_min,
                            p_max,
                            min_x,
                            max_x
                        );
                    }
                    prev_min_x = Some(min_x);
                    prev_max_x = Some(max_x);
                }
            }
        }
    }

    #[test]
    fn test_diagonal_lines_edge_cases_and_orientations() {
        let fg = 0xFFFFFFFF;
        let test_cases = [
            (25, 10), // wide cell (cell_w > cell_h)
            (16, 16), // square cell (cell_w == cell_h)
            (1, 20),  // 1px wide
            (20, 1),  // 1px high
            (1, 1),   // 1x1
            (30, 60), // large cell with thickness > 1
        ];

        for (cw, ch) in test_cases {
            let mut fb = Framebuffer::new(cw + 10, ch + 10);
            for &c in &['╱', '╲', '╳'] {
                fb.clear(0);
                let handled = try_render_primitive(c, 5, 5, cw, ch, fg, &mut fb);
                assert!(handled);
                assert!(fb.pixels.contains(&fg));

                // Every row must have at least one pixel when ch > 0
                for y in 5..(5 + ch) {
                    let has_pixel = (5..(5 + cw))
                        .any(|x| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                    assert!(
                        has_pixel,
                        "Char {} at size {}x{} has empty row at y={}",
                        c, cw, ch, y
                    );
                }

                // Every col must have at least one pixel when cw > 0
                for x in 5..(5 + cw) {
                    let has_pixel = (5..(5 + ch))
                        .any(|y| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                    assert!(
                        has_pixel,
                        "Char {} at size {}x{} has empty col at x={}",
                        c, cw, ch, x
                    );
                }
            }
        }
    }

    #[test]
    fn test_diagonal_collinear_across_cells_and_centered_cross() {
        let cw = 12;
        let ch = 28;
        let fg = 0xFFFFFFFF;
        let mut fb = Framebuffer::new(cw * 2, ch * 2);

        // 1. Test seamless straight diagonal line across two cells
        try_render_primitive('╲', 0, 0, cw, ch, fg, &mut fb);
        try_render_primitive('╲', cw, ch, cw, ch, fg, &mut fb);

        // The transition between cell (0,0) and cell (1,1):
        // Cell 0 bottom row (ch - 1) and Cell 1 top row (ch)
        let row_0_last: Vec<u32> = (0..cw)
            .filter(|&x| fb.pixels[((ch - 1) as usize) * fb.stride + (x as usize)] != 0)
            .collect();
        let row_1_first: Vec<u32> = (cw..(2 * cw))
            .filter(|&x| fb.pixels[(ch as usize) * fb.stride + (x as usize)] != 0)
            .collect();

        assert!(!row_0_last.is_empty());
        assert!(!row_1_first.is_empty());

        // Max x of row (ch-1) and min x of row (ch) must be seamlessly adjacent
        let max_x_row_prev = *row_0_last.last().unwrap();
        let min_x_row_next = *row_1_first.first().unwrap();
        assert_eq!(
            max_x_row_prev,
            cw - 1,
            "Diagonal must reach the exact right boundary of cell 0"
        );
        assert_eq!(
            min_x_row_next, cw,
            "Diagonal must continue seamlessly at exact left boundary of cell 1"
        );

        // Gap elimination check: adjacent rows across boundary must share columns (no checkerboard diagonal gap)
        let all_row_prev: Vec<u32> = (0..(2 * cw))
            .filter(|&x| fb.pixels[((ch - 1) as usize) * fb.stride + (x as usize)] != 0)
            .collect();
        let all_row_next: Vec<u32> = (0..(2 * cw))
            .filter(|&x| fb.pixels[(ch as usize) * fb.stride + (x as usize)] != 0)
            .collect();
        let has_column_overlap = all_row_prev.iter().any(|x| all_row_next.contains(x));
        assert!(
            has_column_overlap,
            "Diagonal line across cell 0 and cell 1 must have overlapping columns between row {} and {} to eliminate visual gap",
            ch - 1,
            ch
        );

        // 2. Test seamless straight diagonal line across two cells for Slash '╱'
        fb.clear(0);
        // Cell 0 at row 1, col 0 (0, ch); Cell 1 at row 0, col 1 (cw, 0)
        try_render_primitive('╱', 0, ch, cw, ch, fg, &mut fb);
        try_render_primitive('╱', cw, 0, cw, ch, fg, &mut fb);

        let slash_row_prev: Vec<u32> = (0..(2 * cw))
            .filter(|&x| fb.pixels[((ch - 1) as usize) * fb.stride + (x as usize)] != 0)
            .collect();
        let slash_row_next: Vec<u32> = (0..(2 * cw))
            .filter(|&x| fb.pixels[(ch as usize) * fb.stride + (x as usize)] != 0)
            .collect();
        let slash_overlap = slash_row_prev.iter().any(|x| slash_row_next.contains(x));
        assert!(
            slash_overlap,
            "Slash '╱' across cells must have overlapping columns between row {} and {} to eliminate visual gap",
            ch - 1,
            ch
        );

        // 3. Test centered symmetry for Cross '╳'
        fb.clear(0);
        try_render_primitive('╳', 0, 0, cw, ch, fg, &mut fb);

        // For every row y, the pixels must have mirror symmetry around the center line (cw / 2.0)
        let mid_x = (cw as f32) / 2.0;
        for dy in 0..ch {
            let pixels_in_row: Vec<u32> = (0..cw)
                .filter(|&x| fb.pixels[(dy as usize) * fb.stride + (x as usize)] != 0)
                .collect();
            assert!(!pixels_in_row.is_empty());
            let min_x = *pixels_in_row.first().unwrap() as f32 + 0.5;
            let max_x = *pixels_in_row.last().unwrap() as f32 + 0.5;
            let center_est = (min_x + max_x) / 2.0;
            assert!(
                (center_est - mid_x).abs() <= 0.5,
                "Cross '╳' must be centered at row dy={}, expected mid {}, got {}",
                dy,
                mid_x,
                center_est
            );
        }
    }

    #[test]
    fn test_smooth_curved_arc_single_corners() {
        let cw = 14;
        let ch = 24;
        let fg = 0xFFFFFFFF;
        let mut fb = Framebuffer::new(cw * 2, ch * 2);

        // Test all four curved corners
        let corners = ['╭', '╮', '╯', '╰'];
        for &c in &corners {
            fb.clear(0);
            let handled = try_render_primitive(c, 0, 0, cw, ch, fg, &mut fb);
            assert!(handled, "Corner {} should be handled", c);
            assert!(
                fb.pixels.contains(&fg),
                "Corner {} must draw solid core pixels",
                c
            );

            // Verify anti-aliased pixels exist (values between 0 and fg)
            let has_anti_aliasing = fb.pixels.iter().any(|&p| p != 0 && p != fg);
            assert!(
                has_anti_aliasing,
                "Corner {} must have smooth anti-aliased curved edge pixels",
                c
            );
        }

        // Verify continuity: ╭ connected to ─ at right edge
        fb.clear(0);
        try_render_primitive('╭', 0, 0, cw, ch, fg, &mut fb);
        try_render_primitive('─', cw, 0, cw, ch, fg, &mut fb);

        let mid_y = ch as usize / 2;
        let left_edge_px = fb.pixels[mid_y * fb.stride + (cw as usize - 1)];
        let right_edge_px = fb.pixels[mid_y * fb.stride + cw as usize];
        assert_eq!(left_edge_px, fg, "╭ right arm must reach right boundary");
        assert_eq!(right_edge_px, fg, "─ left arm must connect at boundary");
    }

    #[test]
    fn test_smooth_curved_arc_double_corners() {
        let cw = 14;
        let ch = 24;
        let fg = 0xFFFFFFFF;
        let mut fb = Framebuffer::new(cw * 2, ch * 2);

        let double_corners = ['╔', '╗', '╚', '╝'];
        for &c in &double_corners {
            fb.clear(0);
            let handled = try_render_primitive(c, 0, 0, cw, ch, fg, &mut fb);
            assert!(handled, "Double corner {} should be handled", c);
            assert!(
                fb.pixels.contains(&fg),
                "Double corner {} must draw solid core pixels",
                c
            );

            // Verify anti-aliased pixels exist
            let has_anti_aliasing = fb.pixels.iter().any(|&p| p != 0 && p != fg);
            assert!(
                has_anti_aliasing,
                "Double corner {} must have anti-aliased edge pixels",
                c
            );
        }

        // Verify continuity: ╔ connected to ═ at right edge
        fb.clear(0);
        try_render_primitive('╔', 0, 0, cw, ch, fg, &mut fb);
        try_render_primitive('═', cw, 0, cw, ch, fg, &mut fb);

        let d_off_y = (ch / 5).max(2);
        let mid_y = ch / 2;
        let y_top = (mid_y - d_off_y) as usize;
        let y_bot = (mid_y + d_off_y) as usize;

        assert_eq!(
            fb.pixels[y_top * fb.stride + (cw as usize - 1)],
            fg,
            "╔ top outer line must reach right boundary"
        );
        assert_eq!(
            fb.pixels[y_top * fb.stride + cw as usize],
            fg,
            "═ top line must connect at boundary"
        );
        assert_eq!(
            fb.pixels[y_bot * fb.stride + (cw as usize - 1)],
            fg,
            "╔ bottom inner line must reach right boundary"
        );
        assert_eq!(
            fb.pixels[y_bot * fb.stride + cw as usize],
            fg,
            "═ bottom line must connect at boundary"
        );
    }

    #[test]
    fn test_smooth_curved_arc_closed_box_connectivity() {
        let cw = 12;
        let ch = 20;
        let fg = 0xFFFFFFFF;
        let mut fb = Framebuffer::new(cw * 2, ch * 2);

        // 1. Single smooth box
        fb.clear(0);
        assert!(try_render_primitive('╭', 0, 0, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╮', cw, 0, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╰', 0, ch, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╯', cw, ch, cw, ch, fg, &mut fb));

        // Horizontal line continuity across top boundary (x = cw - 1 to x = cw)
        let mid_y = (ch / 2) as usize;
        let top_seam_l = fb.pixels[mid_y * fb.stride + (cw as usize - 1)];
        let top_seam_r = fb.pixels[mid_y * fb.stride + cw as usize];
        assert_eq!(
            top_seam_l, fg,
            "Single box top left must reach right boundary"
        );
        assert_eq!(
            top_seam_r, fg,
            "Single box top right must reach left boundary"
        );

        // Vertical line continuity across left boundary (y = ch - 1 to y = ch)
        let mid_x = (cw / 2) as usize;
        let left_seam_t = fb.pixels[(ch as usize - 1) * fb.stride + mid_x];
        let left_seam_b = fb.pixels[ch as usize * fb.stride + mid_x];
        assert_eq!(
            left_seam_t, fg,
            "Single box left top must reach bottom boundary"
        );
        assert_eq!(
            left_seam_b, fg,
            "Single box left bottom must reach top boundary"
        );

        // 2. Double smooth concentric box
        fb.clear(0);
        assert!(try_render_primitive('╔', 0, 0, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╗', cw, 0, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╚', 0, ch, cw, ch, fg, &mut fb));
        assert!(try_render_primitive('╝', cw, ch, cw, ch, fg, &mut fb));

        let d_off_y = (ch / 5).max(2) as usize;
        let y_top = mid_y.saturating_sub(d_off_y);
        let y_bot = mid_y + d_off_y;

        assert_eq!(fb.pixels[y_top * fb.stride + (cw as usize - 1)], fg);
        assert_eq!(fb.pixels[y_top * fb.stride + cw as usize], fg);
        assert_eq!(fb.pixels[y_bot * fb.stride + (cw as usize - 1)], fg);
        assert_eq!(fb.pixels[y_bot * fb.stride + cw as usize], fg);
    }

    #[test]
    fn test_bold_box_alignment_and_no_jutting_pixels() {
        let fg = 0xFFFFFFFF;
        let test_sizes: &[(u32, u32)] = &[(8, 16), (10, 20), (12, 24), (11, 21), (14, 28)];

        for &(cw, ch) in test_sizes {
            let t_light = (cw / 10).max(1);
            let t_heavy = if cw <= t_light {
                cw
            } else {
                (t_light * 2).clamp(t_light + 1, cw)
            };
            let mid_x = cw / 2;
            let mid_y = ch / 2;
            let x_s_heavy = mid_x.saturating_sub(t_heavy / 2);
            let y_s_heavy = mid_y.saturating_sub(t_heavy / 2);

            let max_valid_x = x_s_heavy.saturating_add(t_heavy) - 1;
            let max_valid_y = y_s_heavy.saturating_add(t_heavy) - 1;

            // 1. Top-right corner ┓
            let mut fb = Framebuffer::new(cw, ch);
            assert!(try_render_primitive('┓', 0, 0, cw, ch, fg, &mut fb));
            for y in 0..ch {
                for x in 0..cw {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            x <= max_valid_x,
                            "┓ jutting out to the right: x={} > {}",
                            x,
                            max_valid_x
                        );
                    }
                }
            }

            // 2. Bottom-left corner ┗
            fb.clear(0);
            assert!(try_render_primitive('┗', 0, 0, cw, ch, fg, &mut fb));
            for y in 0..ch {
                for x in 0..cw {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            y <= max_valid_y,
                            "┗ jutting out to the bottom: y={} > {}",
                            y,
                            max_valid_y
                        );
                    }
                }
            }

            // 3. Bottom-right corner ┛
            fb.clear(0);
            assert!(try_render_primitive('┛', 0, 0, cw, ch, fg, &mut fb));
            for y in 0..ch {
                for x in 0..cw {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            x <= max_valid_x,
                            "┛ jutting out to the right: x={} > {}",
                            x,
                            max_valid_x
                        );
                        assert!(
                            y <= max_valid_y,
                            "┛ jutting out to the bottom: y={} > {}",
                            y,
                            max_valid_y
                        );
                    }
                }
            }

            // 4. Right tee ┫
            fb.clear(0);
            assert!(try_render_primitive('┫', 0, 0, cw, ch, fg, &mut fb));
            for y in 0..ch {
                for x in 0..cw {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            x <= max_valid_x,
                            "┫ jutting out to the right: x={} > {}",
                            x,
                            max_valid_x
                        );
                    }
                }
            }

            // 5. Bottom tee ┻
            fb.clear(0);
            assert!(try_render_primitive('┻', 0, 0, cw, ch, fg, &mut fb));
            for y in 0..ch {
                for x in 0..cw {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            y <= max_valid_y,
                            "┻ jutting out to the bottom: y={} > {}",
                            y,
                            max_valid_y
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_bold_box_closed_loop_flush_edges() {
        let fg = 0xFFFFFFFF;
        let test_sizes: &[(u32, u32)] = &[(10, 20), (12, 24), (11, 21), (14, 28)];

        for &(cw, ch) in test_sizes {
            let t_light = (cw / 10).max(1);
            let t_heavy = if cw <= t_light {
                cw
            } else {
                (t_light * 2).clamp(t_light + 1, cw)
            };
            let mid_x = cw / 2;
            let mid_y = ch / 2;
            let x_s_heavy = mid_x.saturating_sub(t_heavy / 2);
            let y_s_heavy = mid_y.saturating_sub(t_heavy / 2);

            let expected_right_edge = 2 * cw + x_s_heavy.saturating_add(t_heavy) - 1;
            let expected_bottom_edge = 2 * ch + y_s_heavy.saturating_add(t_heavy) - 1;
            let expected_top_edge = y_s_heavy;
            let expected_left_edge = x_s_heavy;

            let mut fb = Framebuffer::new(cw * 3, ch * 3);

            // Render 3x3 bold box:
            // ┏ ━ ┓
            // ┃   ┃
            // ┗ ━ ┛
            assert!(try_render_primitive('┏', 0, 0, cw, ch, fg, &mut fb));
            assert!(try_render_primitive('━', cw, 0, cw, ch, fg, &mut fb));
            assert!(try_render_primitive('┓', cw * 2, 0, cw, ch, fg, &mut fb));

            assert!(try_render_primitive('┃', 0, ch, cw, ch, fg, &mut fb));
            assert!(try_render_primitive('┃', cw * 2, ch, cw, ch, fg, &mut fb));

            assert!(try_render_primitive('┗', 0, ch * 2, cw, ch, fg, &mut fb));
            assert!(try_render_primitive('━', cw, ch * 2, cw, ch, fg, &mut fb));
            assert!(try_render_primitive(
                '┛',
                cw * 2,
                ch * 2,
                cw,
                ch,
                fg,
                &mut fb
            ));

            // Verify entire bounding box: no pixels outside expected edges
            for y in 0..(ch * 3) {
                for x in 0..(cw * 3) {
                    if fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0 {
                        assert!(
                            x >= expected_left_edge,
                            "Pixel jutting out to left at ({}, {}), min allowed is {}",
                            x,
                            y,
                            expected_left_edge
                        );
                        assert!(
                            x <= expected_right_edge,
                            "Pixel jutting out to right at ({}, {}), max allowed is {}",
                            x,
                            y,
                            expected_right_edge
                        );
                        assert!(
                            y >= expected_top_edge,
                            "Pixel jutting out to top at ({}, {}), min allowed is {}",
                            x,
                            y,
                            expected_top_edge
                        );
                        assert!(
                            y <= expected_bottom_edge,
                            "Pixel jutting out to bottom at ({}, {}), max allowed is {}",
                            x,
                            y,
                            expected_bottom_edge
                        );
                    }
                }
            }

            // Verify the right column (at cw * 2) has a flush vertical edge:
            // Every row occupied by the right border (from expected_top_edge to expected_bottom_edge)
            // must have its rightmost pixel exactly at expected_right_edge
            for y in expected_top_edge..=expected_bottom_edge {
                let rightmost = (0..(cw * 3))
                    .rev()
                    .find(|&x| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                assert_eq!(
                    rightmost,
                    Some(expected_right_edge),
                    "Right edge at row {} should be flush at {}, but got {:?}",
                    y,
                    expected_right_edge,
                    rightmost
                );
            }

            // Verify the bottom row (at ch * 2) has a flush horizontal edge:
            // Every col occupied by the bottom border (from expected_left_edge to expected_right_edge)
            // must have its bottommost pixel exactly at expected_bottom_edge
            for x in expected_left_edge..=expected_right_edge {
                let bottommost = (0..(ch * 3))
                    .rev()
                    .find(|&y| fb.pixels[(y as usize) * fb.stride + (x as usize)] != 0);
                assert_eq!(
                    bottommost,
                    Some(expected_bottom_edge),
                    "Bottom edge at col {} should be flush at {}, but got {:?}",
                    x,
                    expected_bottom_edge,
                    bottommost
                );
            }
        }
    }

    #[test]
    fn test_straight_line_fastpath_matches_split_arms() {
        let fg = 0xFFFFFFFF;
        let test_sizes: &[(u32, u32)] = &[(8, 16), (10, 20), (11, 21), (12, 24), (14, 28)];

        for &(cw, ch) in test_sizes {
            let t_light = (cw / 10).max(1);
            let t_heavy = if cw <= t_light {
                cw
            } else {
                (t_light * 2).clamp(t_light + 1, cw)
            };
            let mid_x = cw / 2;
            let mid_y = ch / 2;
            let x_s_heavy = mid_x.saturating_sub(t_heavy / 2);
            let y_s_heavy = mid_y.saturating_sub(t_heavy / 2);
            let x_s_light = mid_x.saturating_sub(t_light / 2);
            let y_s_light = mid_y.saturating_sub(t_light / 2);

            // 1. Horizontal heavy ━
            let mut fb_fast = Framebuffer::new(cw, ch);
            let mut fb_split = Framebuffer::new(cw, ch);
            assert!(try_render_primitive('━', 0, 0, cw, ch, fg, &mut fb_fast));
            fb_split.fill_span(0, y_s_heavy, mid_x, t_heavy, fg);
            fb_split.fill_span(mid_x, y_s_heavy, cw.saturating_sub(mid_x), t_heavy, fg);
            assert_eq!(
                fb_fast.pixels, fb_split.pixels,
                "Horizontal heavy fastpath must match split arms at {}x{}",
                cw, ch
            );

            // 2. Horizontal light ─
            fb_fast.clear(0);
            fb_split.clear(0);
            assert!(try_render_primitive('─', 0, 0, cw, ch, fg, &mut fb_fast));
            fb_split.fill_span(0, y_s_light, mid_x, t_light, fg);
            fb_split.fill_span(mid_x, y_s_light, cw.saturating_sub(mid_x), t_light, fg);
            assert_eq!(
                fb_fast.pixels, fb_split.pixels,
                "Horizontal light fastpath must match split arms at {}x{}",
                cw, ch
            );

            // 3. Vertical heavy ┃
            fb_fast.clear(0);
            fb_split.clear(0);
            assert!(try_render_primitive('┃', 0, 0, cw, ch, fg, &mut fb_fast));
            fb_split.fill_span(x_s_heavy, 0, t_heavy, mid_y, fg);
            fb_split.fill_span(x_s_heavy, mid_y, t_heavy, ch.saturating_sub(mid_y), fg);
            assert_eq!(
                fb_fast.pixels, fb_split.pixels,
                "Vertical heavy fastpath must match split arms at {}x{}",
                cw, ch
            );

            // 4. Vertical light │
            fb_fast.clear(0);
            fb_split.clear(0);
            assert!(try_render_primitive('│', 0, 0, cw, ch, fg, &mut fb_fast));
            fb_split.fill_span(x_s_light, 0, t_light, mid_y, fg);
            fb_split.fill_span(x_s_light, mid_y, t_light, ch.saturating_sub(mid_y), fg);
            assert_eq!(
                fb_fast.pixels, fb_split.pixels,
                "Vertical light fastpath must match split arms at {}x{}",
                cw, ch
            );
        }
    }

    #[test]
    fn test_all_powerline_separators_handled() {
        let mut fb = Framebuffer::new(40, 40);
        for cp in 0xE0B0u32..=0xE0BFu32 {
            let c = char::from_u32(cp).unwrap();
            assert!(
                try_render_primitive(c, 5, 5, 10, 20, 0xFFFFFFFF, &mut fb),
                "Powerline char U+{cp:04X} ({c}) must be handled as primitive"
            );
        }
    }

    #[test]
    fn test_powerline_filled_caps_full_height_and_flush_seams() {
        let fg = 0xFFFF8800;
        let left_caps = ['\u{e0b0}', '\u{e0b4}', '\u{e0b8}', '\u{e0bc}'];
        let right_caps = ['\u{e0b2}', '\u{e0b6}', '\u{e0ba}', '\u{e0be}'];

        for (cw, ch) in [(9u32, 18u32), (10, 20), (12, 24)] {
            let px = 4u32;
            let py = 4u32;
            let mut fb = Framebuffer::new(cw + 8, ch + 8);

            for &c in &left_caps {
                fb.clear(0);
                assert!(try_render_primitive(c, px, py, cw, ch, fg, &mut fb));
                // Top and bottom rows must have rendered coverage
                let top_has_px = (0..cw).any(|dx| fb.pixels[py as usize * fb.stride + (px + dx) as usize] != 0);
                let bot_has_px = (0..cw).any(|dx| fb.pixels[(py + ch - 1) as usize * fb.stride + (px + dx) as usize] != 0);
                assert!(top_has_px, "{c} must touch top edge at {cw}x{ch}");
                assert!(bot_has_px, "{c} must touch bottom edge at {cw}x{ch}");
                // Interior rows along the left seam (dx = 0) must be solid fg
                // (For diagonal-corner caps /, the tapered tip row has partial AA coverage by geometry.)
                let y_start = if c == '\u{e0b8}' { 2 } else { 1 };
                let y_end = if c == '\u{e0bc}' { ch.saturating_sub(2) } else { ch.saturating_sub(1) };
                for dy in y_start..y_end {
                    let p = fb.pixels[(py + dy) as usize * fb.stride + px as usize];
                    assert_eq!(p, fg, "{c} left seam must be flush opaque at {cw}x{ch} dy={dy}");
                }
                // Nothing outside the cell box may be modified
                for y in 0..fb.height {
                    for x in 0..fb.width {
                        if x < px || x >= px + cw || y < py || y >= py + ch {
                            assert_eq!(fb.pixels[y as usize * fb.stride + x as usize], 0);
                        }
                    }
                }
            }

            for &c in &right_caps {
                fb.clear(0);
                assert!(try_render_primitive(c, px, py, cw, ch, fg, &mut fb));
                let top_has_px = (0..cw).any(|dx| fb.pixels[py as usize * fb.stride + (px + dx) as usize] != 0);
                let bot_has_px = (0..cw).any(|dx| fb.pixels[(py + ch - 1) as usize * fb.stride + (px + dx) as usize] != 0);
                assert!(top_has_px, "{c} must touch top edge at {cw}x{ch}");
                assert!(bot_has_px, "{c} must touch bottom edge at {cw}x{ch}");
                let right_x = px + cw - 1;
                let y_start = if c == '\u{e0ba}' { 2 } else { 1 };
                let y_end = if c == '\u{e0be}' { ch.saturating_sub(2) } else { ch.saturating_sub(1) };
                for dy in y_start..y_end {
                    let p = fb.pixels[(py + dy) as usize * fb.stride + right_x as usize];
                    assert_eq!(p, fg, "{c} right seam must be flush opaque at {cw}x{ch} dy={dy}");
                }
                for y in 0..fb.height {
                    for x in 0..fb.width {
                        if x < px || x >= px + cw || y < py || y >= py + ch {
                            assert_eq!(fb.pixels[y as usize * fb.stride + x as usize], 0);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_powerline_thin_dividers_stay_in_bounds() {
        let fg = 0xFF00FFAA;
        let thin = ['\u{e0b1}', '\u{e0b3}', '\u{e0b5}', '\u{e0b7}', '\u{e0b9}', '\u{e0bb}', '\u{e0bd}', '\u{e0bf}'];
        let px = 3u32;
        let py = 3u32;
        let cw = 10u32;
        let ch = 20u32;
        let mut fb = Framebuffer::new(cw + 6, ch + 6);

        for &c in &thin {
            fb.clear(0);
            assert!(try_render_primitive(c, px, py, cw, ch, fg, &mut fb));
            let mut inside_count = 0usize;
            for y in 0..fb.height {
                for x in 0..fb.width {
                    let p = fb.pixels[y as usize * fb.stride + x as usize];
                    if x < px || x >= px + cw || y < py || y >= py + ch {
                        assert_eq!(p, 0, "{c} must not draw outside cell bounds");
                    } else if p != 0 {
                        inside_count += 1;
                    }
                }
            }
            assert!(inside_count > 0, "{c} must render visible pixels");
        }
    }
}
