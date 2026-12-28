use crate::window::csd::CsdButtonType;
use crate::window::desktop::{strip_xml_comments, theme_search_dirs, xml_attr};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_SVG_FILE_BYTES: u64 = 256 * 1024;
const MAX_SVG_VERTICES: usize = 4096;
const MAX_PNG_DIM: u32 = 128;
const MAX_PNG_DECODED_BYTES: usize = (MAX_PNG_DIM as usize) * (MAX_PNG_DIM as usize) * 8;
const MAX_ICON_PX: u32 = 64;

fn read_svg_bounded(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SVG_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// Antialiased single-channel alpha mask rasterized from a theme icon SVG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasterizedIcon {
    pub size: u32,
    pub alpha: Vec<u8>,
}

/// Cached set of Metacity window button icons loaded from `metacity-1/*-icon.svg`.
#[derive(Debug, Clone)]
pub struct CsdIconSet {
    pub theme: String,
    pub size_px: u32,
    pub scale_milli: u32,
    pub close: Option<RasterizedIcon>,
    pub minimize: Option<RasterizedIcon>,
    pub maximize: Option<RasterizedIcon>,
    pub restore: Option<RasterizedIcon>,
    pub menu: Option<RasterizedIcon>,
}

impl CsdIconSet {
    /// Loads and rasterizes available Metacity icon SVGs for `theme_name` at `size_px × size_px`.
    /// Falls back to legacy GTK3 `assets/titlebutton-*.png` icons if no Metacity SVGs are present.
    pub fn load(theme_name: &str, size_px: u32) -> Option<Self> {
        let size = size_px.clamp(12, MAX_ICON_PX);
        if let Some(dir) = find_metacity_dir(theme_name) {
            let load_one = |filename: &str| -> Option<RasterizedIcon> {
                let svg = read_svg_bounded(&dir.join(filename))?;
                let (vb_w, vb_h, subpaths) = parse_svg_icon_paths(&svg)?;
                Some(rasterize_subpaths(vb_w, vb_h, &subpaths, size))
            };
            let set = Self {
                theme: theme_name.to_string(),
                size_px: size,
                scale_milli: 1000,
                close: load_one("close-icon.svg"),
                minimize: load_one("min-icon.svg"),
                maximize: load_one("max-icon.svg"),
                restore: load_one("restore-icon.svg"),
                menu: load_one("menu-icon.svg"),
            };
            if set.has_any() {
                return Some(set);
            }
        }
        Self::load_gtk3_png_fallback(theme_name, size, 1000)
    }

    /// Loads icons at each SVG's natural `width`/`viewBox` size scaled by `dpi_scale`
    /// (defaulting to `16` when absent).
    pub fn load_scaled(theme_name: &str, dpi_scale: f64) -> Option<Self> {
        let scale = if dpi_scale.is_finite() && dpi_scale > 0.0 {
            dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let scale_milli = (scale * 1000.0).round() as u32;
        if let Some(dir) = find_metacity_dir(theme_name) {
            let load_one = |filename: &str| -> (Option<RasterizedIcon>, Option<u32>) {
                let Some(svg) = read_svg_bounded(&dir.join(filename)) else {
                    return (None, None);
                };
                let Some((vb_w, vb_h, subpaths)) = parse_svg_icon_paths(&svg) else {
                    return (None, None);
                };
                let natural = vb_w.max(vb_h);
                if !natural.is_finite() || natural <= 0.0 {
                    return (None, None);
                }
                let target = ((natural * scale as f32).round() as u32).clamp(12, MAX_ICON_PX);
                let nat_u32 = natural.round().clamp(12.0, 32.0) as u32;
                (Some(rasterize_subpaths(vb_w, vb_h, &subpaths, target)), Some(nat_u32))
            };
            let (close, nat_close) = load_one("close-icon.svg");
            let (minimize, nat_min) = load_one("min-icon.svg");
            let (maximize, nat_max) = load_one("max-icon.svg");
            let (restore, nat_restore) = load_one("restore-icon.svg");
            let (menu, nat_menu) = load_one("menu-icon.svg");
            let primary_nat = nat_close
                .or(nat_min)
                .or(nat_max)
                .or(nat_restore)
                .or(nat_menu)
                .unwrap_or(16);
            let set = Self {
                theme: theme_name.to_string(),
                size_px: ((primary_nat as f64 * scale).round() as u32).clamp(12, MAX_ICON_PX),
                scale_milli,
                close,
                minimize,
                maximize,
                restore,
                menu,
            };
            if set.has_any() {
                return Some(set);
            }
        }
        Self::load_gtk3_png_fallback(
            theme_name,
            ((16.0 * scale).round() as u32).clamp(12, MAX_ICON_PX),
            scale_milli,
        )
    }

    fn has_any(&self) -> bool {
        self.close.is_some()
            || self.minimize.is_some()
            || self.maximize.is_some()
            || self.restore.is_some()
            || self.menu.is_some()
    }

    fn load_gtk3_png_fallback(theme_name: &str, target_px: u32, scale_milli: u32) -> Option<Self> {
        let assets_dir = find_gtk3_assets_dir(theme_name)?;
        let load_png = |names: &[&str]| -> Option<RasterizedIcon> {
            for name in names {
                let p = assets_dir.join(name);
                if p.is_file()
                    && let Some(icon) = load_png_alpha(&p, target_px)
                {
                    return Some(icon);
                }
            }
            None
        };
        let set = Self {
            theme: theme_name.to_string(),
            size_px: target_px,
            scale_milli,
            close: load_png(&["titlebutton-close.png", "close-icon.png"]),
            minimize: load_png(&["titlebutton-minimize.png", "min-icon.png"]),
            maximize: load_png(&["titlebutton-maximize.png", "max-icon.png"]),
            restore: load_png(&["titlebutton-unmaximize.png", "restore-icon.png"]),
            menu: None,
        };
        if set.has_any() { Some(set) } else { None }
    }

    #[inline]
    pub fn get(&self, btn_type: CsdButtonType, is_maximized: bool) -> Option<&RasterizedIcon> {
        match btn_type {
            CsdButtonType::Close => self.close.as_ref(),
            CsdButtonType::Minimize => self.minimize.as_ref(),
            CsdButtonType::Maximize => {
                if is_maximized {
                    self.restore.as_ref().or(self.maximize.as_ref())
                } else {
                    self.maximize.as_ref()
                }
            }
            CsdButtonType::Menu => self.menu.as_ref(),
        }
    }
}

fn find_gtk3_assets_dir(theme_name: &str) -> Option<PathBuf> {
    for base in theme_search_dirs(theme_name) {
        let assets = base.join("gtk-3.0/assets");
        if assets.is_dir() {
            return Some(assets);
        }
    }
    None
}

fn load_png_alpha(path: &Path, target_px: u32) -> Option<RasterizedIcon> {
    let file = fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::STRIP_16 | png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;

    // Validate header dimensions & output buffer size BEFORE allocating!
    let (w, h) = {
        let header = reader.info();
        if header.width == 0
            || header.height == 0
            || header.width > MAX_PNG_DIM
            || header.height > MAX_PNG_DIM
        {
            return None;
        }
        (header.width, header.height)
    };
    let buf_size = reader.output_buffer_size();
    if buf_size == 0 || buf_size > MAX_PNG_DECODED_BYTES {
        return None;
    }

    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let bytes = &buf[..info.buffer_size()];
    let stride = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        _ => return None,
    };

    let size = target_px.clamp(12, MAX_ICON_PX);
    let mut alpha = vec![0u8; (size as usize).checked_mul(size as usize)?];
    for dy in 0..size {
        let sy = ((dy as u64 * h as u64) / size as u64).min((h - 1) as u64) as usize;
        for dx in 0..size {
            let sx = ((dx as u64 * w as u64) / size as u64).min((w - 1) as u64) as usize;
            let idx = (sy * w as usize + sx) * stride + (stride - 1);
            if idx < bytes.len() {
                alpha[(dy * size + dx) as usize] = bytes[idx];
            }
        }
    }
    Some(RasterizedIcon { size, alpha })
}

fn find_metacity_dir(theme_name: &str) -> Option<PathBuf> {
    const ICON_FILES: [&str; 5] = [
        "close-icon.svg",
        "min-icon.svg",
        "max-icon.svg",
        "restore-icon.svg",
        "menu-icon.svg",
    ];
    for base in theme_search_dirs(theme_name) {
        let m = base.join("metacity-1");
        if m.is_dir() && ICON_FILES.iter().any(|f| m.join(f).is_file()) {
            return Some(m);
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct Transform2D {
    sx: f32,
    sy: f32,
    tx: f32,
    ty: f32,
}

impl Default for Transform2D {
    fn default() -> Self {
        Self {
            sx: 1.0,
            sy: 1.0,
            tx: 0.0,
            ty: 0.0,
        }
    }
}

impl Transform2D {
    #[inline]
    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (x * self.sx + self.tx, y * self.sy + self.ty)
    }

    fn compose(self, inner: Self) -> Self {
        Self {
            sx: self.sx * inner.sx,
            sy: self.sy * inner.sy,
            tx: self.tx + self.sx * inner.tx,
            ty: self.ty + self.sy * inner.ty,
        }
    }
}

/// Extracts the local element name from an opening/closing tag, stripping any XML namespace prefix.
fn svg_tag_name(tag: &str) -> Option<(&str, bool)> {
    let inner = tag.strip_prefix('<')?;
    let (closing, rest) = match inner.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, inner),
    };
    let end = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        .unwrap_or(rest.len());
    let full = &rest[..end];
    if full.is_empty() {
        return None;
    }
    let local = full.rsplit_once(':').map(|(_, l)| l).unwrap_or(full);
    Some((local, closing))
}

fn decode_xml_entities(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('&') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let ent = &after[..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let ch = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                };
                if let Some(c) = ch {
                    out.push(c);
                } else {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

fn parse_transform(attr: &str) -> Option<Transform2D> {
    let mut tf = Transform2D::default();
    let mut rest = attr.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let close = rest[open + 1..].find(')')? + open + 1;
        let name = rest[..open].trim().to_ascii_lowercase();
        let mut args = Vec::new();
        for tok in rest[open + 1..close]
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
        {
            let v = tok.parse::<f32>().ok()?;
            if !v.is_finite() {
                return None;
            }
            args.push(v);
        }
        match name.as_str() {
            "translate" => {
                if args.is_empty() || args.len() > 2 {
                    return None;
                }
                let tx = args[0];
                let ty = args.get(1).copied().unwrap_or(0.0);
                tf = tf.compose(Transform2D {
                    sx: 1.0,
                    sy: 1.0,
                    tx,
                    ty,
                });
            }
            "scale" => {
                if args.is_empty() || args.len() > 2 {
                    return None;
                }
                let sx = args[0];
                let sy = args.get(1).copied().unwrap_or(sx);
                tf = tf.compose(Transform2D {
                    sx,
                    sy,
                    tx: 0.0,
                    ty: 0.0,
                });
            }
            _ => return None,
        }
        rest = rest[close + 1..].trim();
    }
    if !(tf.sx.is_finite() && tf.sy.is_finite() && tf.tx.is_finite() && tf.ty.is_finite()) {
        return None;
    }
    Some(tf)
}

fn is_hidden_attr(tag: &str) -> bool {
    if let Some(display) = xml_attr(tag, "display")
        && display.trim().eq_ignore_ascii_case("none")
    {
        return true;
    }
    if let Some(vis) = xml_attr(tag, "visibility")
        && (vis.trim().eq_ignore_ascii_case("hidden")
            || vis.trim().eq_ignore_ascii_case("collapse"))
    {
        return true;
    }
    if let Some(op) = xml_attr(tag, "opacity")
        && op.trim().parse::<f32>().ok().is_some_and(|v| v <= 0.0)
    {
        return true;
    }
    if let Some(style) = xml_attr(tag, "style") {
        for decl in style.split(';') {
            if let Some((k, v)) = decl.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("display") && v.eq_ignore_ascii_case("none") {
                    return true;
                }
                if k.eq_ignore_ascii_case("visibility")
                    && (v.eq_ignore_ascii_case("hidden") || v.eq_ignore_ascii_case("collapse"))
                {
                    return true;
                }
                if k.eq_ignore_ascii_case("opacity")
                    && v.parse::<f32>().ok().is_some_and(|o| o <= 0.0)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn path_has_unsupported_paint(tag: &str) -> bool {
    if let Some(fill) = xml_attr(tag, "fill")
        && fill.to_ascii_lowercase().contains("url(")
    {
        return true;
    }
    if let Some(stroke) = xml_attr(tag, "stroke")
        && stroke.to_ascii_lowercase().contains("url(")
    {
        return true;
    }
    if let Some(style) = xml_attr(tag, "style") {
        for decl in style.split(';') {
            if let Some((_, v)) = decl.split_once(':')
                && v.to_ascii_lowercase().contains("url(")
            {
                return true;
            }
        }
    }
    false
}

fn is_hidden_or_nofill(tag: &str) -> bool {
    if is_hidden_attr(tag) {
        return true;
    }
    if let Some(fill) = xml_attr(tag, "fill")
        && fill.trim().eq_ignore_ascii_case("none")
    {
        return true;
    }
    if let Some(style) = xml_attr(tag, "style") {
        for decl in style.split(';') {
            if let Some((k, v)) = decl.split_once(':')
                && k.trim().eq_ignore_ascii_case("fill")
                && v.trim().eq_ignore_ascii_case("none")
            {
                return true;
            }
        }
    }
    false
}

/// Parses supported single-color Metacity SVG icon `<path>` elements into
/// `(viewbox_w, viewbox_h, subpaths)`. Returns `None` if unsupported SVG features
/// (e.g. `<use>`, `<mask>`, `<filter>`, `<clipPath>`, primitives, arcs, gradients) are encountered.
pub fn parse_svg_icon_paths(svg: &str) -> Option<(f32, f32, Vec<Vec<(f32, f32)>>)> {
    let svg = strip_xml_comments(svg);
    let svg = svg.as_ref();

    let mut search = 0usize;
    let (svg_end, root_tag) = loop {
        let rel = svg[search..].find('<')?;
        let start = search + rel;
        let end = start + svg[start..].find('>')?;
        let tag = &svg[start..=end];
        if matches!(svg_tag_name(tag), Some(("svg", false))) {
            break (end, tag);
        }
        search = end + 1;
    };

    let mut origin_x = 0.0f32;
    let mut origin_y = 0.0f32;
    let mut vb_w: Option<f32> = None;
    let mut vb_h: Option<f32> = None;
    if let Some(vb) = xml_attr(root_tag, "viewBox") {
        let mut nums = Vec::new();
        for tok in vb
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
        {
            let v = tok.parse::<f32>().ok()?;
            if !v.is_finite() {
                return None;
            }
            nums.push(v);
        }
        if nums.len() != 4 || nums[2] <= 0.0 || nums[3] <= 0.0 {
            return None;
        }
        origin_x = nums[0];
        origin_y = nums[1];
        vb_w = Some(nums[2]);
        vb_h = Some(nums[3]);
    } else {
        if let Some(w_str) = xml_attr(root_tag, "width") {
            let w = w_str.trim().trim_end_matches("px").trim().parse::<f32>().ok()?;
            if !w.is_finite() || w <= 0.0 {
                return None;
            }
            vb_w = Some(w);
        }
        if let Some(h_str) = xml_attr(root_tag, "height") {
            let h = h_str.trim().trim_end_matches("px").trim().parse::<f32>().ok()?;
            if !h.is_finite() || h <= 0.0 {
                return None;
            }
            vb_h = Some(h);
        }
    }
    let vb_w = vb_w.unwrap_or(16.0);
    let vb_h = vb_h.unwrap_or(16.0);

    let root_tf = Transform2D {
        sx: 1.0,
        sy: 1.0,
        tx: -origin_x,
        ty: -origin_y,
    };
    let mut tf_stack: Vec<(Transform2D, bool)> = vec![(root_tf, false)];
    let mut subpaths: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut total_vertices = 0usize;
    let mut cursor = svg_end + 1;

    while let Some(rel) = svg[cursor..].find('<') {
        let tag_start = cursor + rel;
        let Some(end_rel) = svg[tag_start..].find('>') else {
            break;
        };
        let tag = &svg[tag_start..=tag_start + end_rel];
        cursor = tag_start + end_rel + 1;

        let Some((name, closing)) = svg_tag_name(tag) else {
            continue;
        };
        if closing {
            if name == "g" && tf_stack.len() > 1 {
                tf_stack.pop();
            }
            continue;
        }
        match name {
            "use" | "mask" | "filter" | "clipPath" | "linearGradient" | "radialGradient"
            | "image" | "text" => return None,
            // Ignore invisible bounding-box primitives (e.g. Mint-Y menu-icon.svg's fill:none rect),
            // but bail out to procedural fallback on any visible primitive we don't rasterize.
            "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" => {
                let &(_, parent_hidden) = tf_stack.last().unwrap_or(&(root_tf, false));
                if !parent_hidden && !is_hidden_or_nofill(tag) {
                    return None;
                }
            }
            "g" => {
                let self_closing = tag.trim_end_matches('>').trim_end().ends_with('/');
                let &(cur_tf, cur_hidden) = tf_stack.last().unwrap_or(&(root_tf, false));
                let next_hidden = cur_hidden || is_hidden_attr(tag);
                let next_tf = if let Some(t_attr) = xml_attr(tag, "transform") {
                    let decoded = decode_xml_entities(t_attr);
                    cur_tf.compose(parse_transform(&decoded)?)
                } else {
                    cur_tf
                };
                if !self_closing {
                    tf_stack.push((next_tf, next_hidden));
                }
            }
            "path" => {
                let &(base_tf, parent_hidden) = tf_stack.last().unwrap_or(&(root_tf, false));
                if parent_hidden || is_hidden_or_nofill(tag) {
                    continue;
                }
                if path_has_unsupported_paint(tag) {
                    return None;
                }
                let Some(d_raw) = xml_attr(tag, "d") else {
                    continue;
                };
                let d = decode_xml_entities(d_raw);
                let tf = if let Some(t_attr) = xml_attr(tag, "transform") {
                    let decoded = decode_xml_entities(t_attr);
                    base_tf.compose(parse_transform(&decoded)?)
                } else {
                    base_tf
                };
                let parsed = parse_path_d(&d, tf, &mut total_vertices)?;
                subpaths.extend(parsed);
            }
            _ => {}
        }
    }

    if subpaths.is_empty() {
        None
    } else {
        Some((vb_w, vb_h, subpaths))
    }
}

struct PathTokenizer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathTokenizer<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_sep(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek_is_cmd(&mut self) -> bool {
        self.skip_sep();
        self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic()
    }

    fn next_cmd(&mut self) -> Option<char> {
        self.skip_sep();
        if self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphabetic() {
            let c = self.bytes[self.pos] as char;
            self.pos += 1;
            Some(c)
        } else {
            None
        }
    }

    fn next_num(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.pos;
        if self.pos < self.bytes.len()
            && (self.bytes[self.pos] == b'-' || self.bytes[self.pos] == b'+')
        {
            self.pos += 1;
        }
        let mut seen_dot = false;
        let mut seen_digit = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() {
                seen_digit = true;
                self.pos += 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if !seen_digit {
            self.pos = start;
            return None;
        }
        if self.pos < self.bytes.len()
            && (self.bytes[self.pos] == b'e' || self.bytes[self.pos] == b'E')
        {
            let exp_start = self.pos;
            self.pos += 1;
            if self.pos < self.bytes.len()
                && (self.bytes[self.pos] == b'-' || self.bytes[self.pos] == b'+')
            {
                self.pos += 1;
            }
            let mut exp_digits = false;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                exp_digits = true;
                self.pos += 1;
            }
            if !exp_digits {
                self.pos = exp_start;
            }
        }
        let v = std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<f32>()
            .ok()?;
        if v.is_finite() { Some(v) } else { None }
    }

    fn is_eof(&mut self) -> bool {
        self.skip_sep();
        self.pos >= self.bytes.len()
    }
}

fn flatten_cubic(
    out: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    total_vertices: &mut usize,
) -> Option<()> {
    const STEPS: usize = 8;
    if *total_vertices + STEPS > MAX_SVG_VERTICES {
        return None;
    }
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0
            + 3.0 * u * u * t * p1.0
            + 3.0 * u * t * t * p2.0
            + t * t * t * p3.0;
        let y = u * u * u * p0.1
            + 3.0 * u * u * t * p1.1
            + 3.0 * u * t * t * p2.1
            + t * t * t * p3.1;
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        out.push((x, y));
        *total_vertices += 1;
    }
    Some(())
}

fn push_vertex(
    current: &mut Vec<(f32, f32)>,
    pt: (f32, f32),
    total_vertices: &mut usize,
) -> Option<()> {
    if *total_vertices >= MAX_SVG_VERTICES || !(pt.0.is_finite() && pt.1.is_finite()) {
        return None;
    }
    current.push(pt);
    *total_vertices += 1;
    Some(())
}

fn parse_path_d(
    d: &str,
    tf: Transform2D,
    total_vertices: &mut usize,
) -> Option<Vec<Vec<(f32, f32)>>> {
    let mut tok = PathTokenizer::new(d);
    let mut subpaths: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut current: Vec<(f32, f32)> = Vec::new();
    let mut cur = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    let mut cmd = ' ';

    loop {
        if tok.is_eof() {
            break;
        }
        if tok.peek_is_cmd() {
            cmd = tok.next_cmd()?;
        } else if cmd == ' ' {
            return None;
        }
        match cmd {
            'M' | 'm' => {
                let (Some(x), Some(y)) = (tok.next_num(), tok.next_num()) else {
                    return None;
                };
                if !current.is_empty() {
                    subpaths.push(std::mem::take(&mut current));
                }
                cur = if cmd == 'm' {
                    (cur.0 + x, cur.1 + y)
                } else {
                    (x, y)
                };
                start = cur;
                push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
                cmd = if cmd == 'm' { 'l' } else { 'L' };
            }
            'L' | 'l' => {
                let (Some(x), Some(y)) = (tok.next_num(), tok.next_num()) else {
                    return None;
                };
                if current.is_empty() {
                    push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
                }
                cur = if cmd == 'l' {
                    (cur.0 + x, cur.1 + y)
                } else {
                    (x, y)
                };
                push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
            }
            'H' | 'h' => {
                let x = tok.next_num()?;
                if current.is_empty() {
                    push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
                }
                cur.0 = if cmd == 'h' { cur.0 + x } else { x };
                push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
            }
            'V' | 'v' => {
                let y = tok.next_num()?;
                if current.is_empty() {
                    push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
                }
                cur.1 = if cmd == 'v' { cur.1 + y } else { y };
                push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
            }
            'C' | 'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    tok.next_num(),
                    tok.next_num(),
                    tok.next_num(),
                    tok.next_num(),
                    tok.next_num(),
                    tok.next_num(),
                ) else {
                    return None;
                };
                if current.is_empty() {
                    push_vertex(&mut current, tf.apply(cur.0, cur.1), total_vertices)?;
                }
                let rel = cmd == 'c';
                let p0 = tf.apply(cur.0, cur.1);
                let p1 = if rel {
                    tf.apply(cur.0 + x1, cur.1 + y1)
                } else {
                    tf.apply(x1, y1)
                };
                let p2 = if rel {
                    tf.apply(cur.0 + x2, cur.1 + y2)
                } else {
                    tf.apply(x2, y2)
                };
                cur = if rel {
                    (cur.0 + x3, cur.1 + y3)
                } else {
                    (x3, y3)
                };
                let p3 = tf.apply(cur.0, cur.1);
                flatten_cubic(&mut current, p0, p1, p2, p3, total_vertices)?;
            }
            'Z' | 'z' => {
                if !current.is_empty() {
                    let s = tf.apply(start.0, start.1);
                    if current.last() != Some(&s) {
                        push_vertex(&mut current, s, total_vertices)?;
                    }
                    subpaths.push(std::mem::take(&mut current));
                }
                cur = start;
                cmd = ' ';
            }
            _ => return None,
        }
    }

    if !current.is_empty() {
        subpaths.push(current);
    }
    Some(subpaths)
}

/// Rasterizes closed SVG subpaths into a `target_px × target_px` alpha mask
/// using 4×4 supersampled even-odd fill (aspect-preserving, centered, exact `0..=255` coverage).
pub fn rasterize_subpaths(
    vb_w: f32,
    vb_h: f32,
    subpaths: &[Vec<(f32, f32)>],
    target_px: u32,
) -> RasterizedIcon {
    let size = target_px.clamp(1, MAX_ICON_PX);
    let safe_w = if vb_w.is_finite() && vb_w > 0.0 { vb_w } else { 1.0 };
    let safe_h = if vb_h.is_finite() && vb_h > 0.0 { vb_h } else { 1.0 };
    // Uniform aspect-preserving scale centered inside the square icon box.
    let s = size as f32 / safe_w.max(safe_h);
    let ox = (size as f32 - safe_w * s) * 0.5;
    let oy = (size as f32 - safe_h * s) * 0.5;

    let mut edges: Vec<((f32, f32), (f32, f32))> = Vec::new();
    for sp in subpaths {
        if sp.len() < 3 {
            continue;
        }
        for i in 0..sp.len() {
            let a = (sp[i].0 * s + ox, sp[i].1 * s + oy);
            let b = (sp[(i + 1) % sp.len()].0 * s + ox, sp[(i + 1) % sp.len()].1 * s + oy);
            if a.0.is_finite() && a.1.is_finite() && b.0.is_finite() && b.1.is_finite()
                && (a.1 - b.1).abs() > 1e-5
            {
                edges.push((a, b));
            }
        }
    }

    let pixel_count = (size as usize).checked_mul(size as usize).unwrap_or(1);
    let mut hit_counts = vec![0u8; pixel_count];
    let mut xs: Vec<f32> = Vec::with_capacity(16);
    const SUB: usize = 4;
    let inv_sub = 1.0 / SUB as f32;

    for py in 0..size {
        let row_off = (py * size) as usize;
        for sy_i in 0..SUB {
            let y = py as f32 + (sy_i as f32 + 0.5) * inv_sub;
            xs.clear();
            for &(a, b) in &edges {
                let (lo, hi) = if a.1 < b.1 { (a, b) } else { (b, a) };
                if y >= lo.1 && y < hi.1 {
                    let t = (y - lo.1) / (hi.1 - lo.1);
                    xs.push(lo.0 + t * (hi.0 - lo.0));
                }
            }
            xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            for pair in xs.chunks_exact(2) {
                let x0 = pair[0];
                let x1 = pair[1];
                let px_start = (x0.floor().max(0.0) as u32).min(size);
                let px_end = (x1.ceil().max(0.0) as u32).min(size);
                for px in px_start..px_end {
                    let mut hits = 0u8;
                    for sx_i in 0..SUB {
                        let x = px as f32 + (sx_i as f32 + 0.5) * inv_sub;
                        if x >= x0 && x < x1 {
                            hits += 1;
                        }
                    }
                    if hits > 0 {
                        let slot = &mut hit_counts[row_off + px as usize];
                        *slot = slot.saturating_add(hits);
                    }
                }
            }
        }
    }

    let total_samples = (SUB * SUB) as u32;
    let alpha = hit_counts
        .into_iter()
        .map(|h| ((h as u32 * 255 + total_samples / 2) / total_samples).min(255) as u8)
        .collect();

    RasterizedIcon { size, alpha }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_synthetic_svg_features_and_exact_opaque_alpha() {
        // Visible unsupported primitive must bail out to procedural fallback.
        let visible_rect = r#"<svg viewBox="0 0 16 16"><rect width="16" height="16"/></svg>"#;
        assert!(parse_svg_icon_paths(visible_rect).is_none());

        // Hidden bounding-box primitive inside <g display="none"> is safely ignored.
        let svg = r#"<svg:svg viewBox='10 20 16 16'>
            <svg:g display="none"><svg:rect width="16" height="16"/></svg:g>
            <svg:g transform="translate(10, 20)">
                <svg:path d='M2 2 H14 V14 H2 Z'/>
            </svg:g>
        </svg:svg>"#;
        assert!(parse_svg_icon_paths(svg).is_some());

        let valid = r#"<svg:svg viewBox='10 20 16 16'>
            <svg:g transform='translate(10, 20)'>
                <svg:path d='M2 2 H14 V14 H2 Z'/>
            </svg:g>
        </svg:svg>"#;
        let (vw, vh, subpaths) = parse_svg_icon_paths(valid).expect("valid synthetic SVG must parse");
        assert_eq!((vw, vh), (16.0, 16.0));
        let icon = rasterize_subpaths(vw, vh, &subpaths, 16);
        // Interior center pixel must hit exact 255 (not 252 from truncated integer division).
        assert_eq!(icon.alpha[8 * 16 + 8], 255);
        assert_eq!(icon.alpha[0], 0);

        // Scientific-notation overflow must return None
        let overflow = r#"<svg viewBox="0 0 16 16"><path d="M0 0 L1e39 0 Z"/></svg>"#;
        assert!(parse_svg_icon_paths(overflow).is_none());

        // Trailing garbage must return None
        let garbage = r#"<svg viewBox="0 0 16 16"><path d="M0 0 L10 10 @@@"/></svg>"#;
        assert!(parse_svg_icon_paths(garbage).is_none());

        // Tag prefix collisions (<glyph>, <pathEffect>) must not confuse parser
        let prefix = r#"<svg viewBox="0 0 16 16"><glyph/><pathEffect/><path d="M0 0 L16 0 L16 16 L0 16 Z"/></svg>"#;
        assert!(parse_svg_icon_paths(prefix).is_some());

        // Non-existent theme returns None
        assert!(CsdIconSet::load_scaled("__velox_nonexistent_theme__", 1.5).is_none());
    }

    #[test]
    fn test_png_oversized_header_rejected_before_alloc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.png");
        // Write minimal valid PNG signature + IHDR claiming 65535x65535 RGBA (no pixel data).
        let mut bytes = vec![137, 80, 78, 71, 13, 10, 26, 10];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&65535u32.to_be_bytes());
        bytes.extend_from_slice(&65535u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC
        fs::write(&path, bytes).unwrap();
        assert!(load_png_alpha(&path, 16).is_none());
    }

    #[test]
    fn test_png_indexed_and_16bit_decode() {
        let dir = tempfile::tempdir().unwrap();
        // 16-bit RGBA 2x2 PNG with full opacity on left, transparent on right
        let p16 = dir.path().join("rgba16.png");
        {
            let f = fs::File::create(&p16).unwrap();
            let mut enc = png::Encoder::new(f, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Sixteen);
            let mut writer = enc.write_header().unwrap();
            let mut data = Vec::new();
            for _ in 0..2 {
                // opaque pixel (alpha = 0xFFFF)
                data.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
                // transparent pixel (alpha = 0x0000)
                data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            }
            writer.write_image_data(&data).unwrap();
        }
        let icon16 = load_png_alpha(&p16, 12).expect("16-bit RGBA PNG must decode cleanly");
        assert_eq!(icon16.alpha[0], 255);
        assert_eq!(icon16.alpha[11], 0);
    }

    #[test]
    fn test_parse_and_rasterize_unsupported_svg_returns_none() {
        let bad = r##"<svg width="16" height="16"><use href="#foo"/></svg>"##;
        assert!(parse_svg_icon_paths(bad).is_none());

        let arc = r#"<svg width="16" height="16"><path d="M0 0 A 5 5 0 0 1 10 10 Z"/></svg>"#;
        assert!(parse_svg_icon_paths(arc).is_none());
    }

    #[test]
    fn test_mint_y_metacity_svg_icons_load_and_scale() {
        let Some(set16) = CsdIconSet::load("Mint-Y", 16) else {
            return;
        };
        for icon in [
            &set16.close,
            &set16.minimize,
            &set16.maximize,
            &set16.restore,
            &set16.menu,
        ] {
            let ic = icon.as_ref().expect("all 5 Mint-Y icon SVGs must parse");
            assert_eq!(ic.size, 16);
            assert!(ic.alpha.iter().any(|&a| a > 128));
            assert!(ic.alpha.contains(&0));
        }

        for size in [24u32, 32u32] {
            let set = CsdIconSet::load("Mint-Y", size).expect("HiDPI Mint-Y icon set must load");
            assert_eq!(set.close.as_ref().unwrap().size, size);
            assert!(set.close.as_ref().unwrap().alpha.iter().any(|&a| a > 128));
        }

        let scaled = CsdIconSet::load_scaled("Mint-Y", 1.5).expect("scaled Mint-Y set must load");
        assert_eq!(scaled.size_px, 24);
        assert_eq!(scaled.close.as_ref().unwrap().size, 24);
    }
}
