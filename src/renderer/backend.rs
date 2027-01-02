use crate::config::config::Config;
use crate::renderer::CpuRenderer;
use crate::renderer::background::BackgroundSettings;
use crate::theme::theme::Theme;
use crate::window::PlatformWindow;

/// Structured error describing failure at any stage of software renderer initialization.
#[derive(Debug)]
pub enum RendererInitError {
    WindowCreation(String),
    Font(crate::font::resolved::FontError),
}

impl std::fmt::Display for RendererInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowCreation(e) => write!(f, "Failed to create OS window: {}", e),
            Self::Font(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for RendererInitError {}

pub type WindowAndRenderer = (PlatformWindow, CpuRenderer);

/// Pre-resolved font and theme assets that can be computed concurrently with OS window creation.
pub struct ResolvedStartupAssets {
    pub theme: Theme,
    pub font_set: crate::font::resolved::ResolvedFontSet,
    pub metrics: crate::renderer::glyph::FontMetrics,
    pub font_size: f32,
    pub font_scale_multiplier: f32,
    pub line_height: f32,
    pub tab_font_size: f32,
    pub bold_is_bright: bool,
    pub opacity: f32,
}

/// Resolve theme, primary font set, and cell metrics without touching any display connection.
pub fn resolve_startup_assets(config: &Config) -> Result<ResolvedStartupAssets, RendererInitError> {
    let theme = Theme::from_config(config);
    let font_size = config.font_size().max(1.0);
    let font_scale_multiplier = config.font_scale_multiplier().unwrap_or(1.5);
    let line_height = config.line_height().unwrap_or(1.0);
    let effective_lh = if line_height > 0.1 && line_height <= 5.0 {
        line_height
    } else {
        1.0
    };
    let tab_font_size = config.tab_font_size();
    let bold_is_bright = config.bold_is_bright().unwrap_or(true);
    let opacity = config.opacity();

    let font_set = crate::font::resolved::ResolvedFontSet::try_resolve_fast(config.font_family())
        .map_err(RendererInitError::Font)?;

    let px_size = (font_size * font_scale_multiplier).round().max(1.0);
    let scale = ab_glyph::PxScale::from(px_size);
    let metrics = crate::renderer::glyph::compute_font_cell_metrics_with_line_height(
        &font_set.regular.font,
        scale,
        effective_lh,
    );

    Ok(ResolvedStartupAssets {
        theme,
        font_set,
        metrics,
        font_size,
        font_scale_multiplier,
        line_height: effective_lh,
        tab_font_size,
        bold_is_bright,
        opacity,
    })
}

/// Construct `CpuRenderer` from pre-resolved assets and window dimensions.
pub fn create_renderer_from_assets(
    assets: ResolvedStartupAssets,
    win_width: u32,
    win_height: u32,
    config: &Config,
) -> (CpuRenderer, Theme) {
    let mut renderer = CpuRenderer::from_resolved_parts(
        assets.font_set,
        assets.font_size,
        assets.font_scale_multiplier,
        assets.line_height,
        assets.tab_font_size,
        assets.metrics,
        &assets.theme,
        win_width,
        win_height,
        assets.bold_is_bright,
        assets.opacity,
    );
    if let Some(nfs) = config.nerd_font_scale() {
        renderer.set_nerd_font_scale(nfs);
    }
    renderer.set_background(BackgroundSettings::from_config(config));
    (renderer, assets.theme)
}

/// Create a zero-C-dependency platform window (X11 / Wayland) and its pure CPU software renderer.
pub fn create_window_and_renderer(
    title: &str,
    width: u32,
    height: u32,
    config: &Config,
) -> Result<WindowAndRenderer, RendererInitError> {
    let theme = Theme::from_config(config);
    let font_size = config.font_size();
    let font_scale_multiplier = config.font_scale_multiplier().unwrap_or(1.5);
    let bold_is_bright = config.bold_is_bright().unwrap_or(true);
    let opacity = config.opacity();
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let bg_pixel =
        crate::renderer::color::PackedColor::from_premultiplied(theme.default_bg, alpha).to_u32();

    let window = PlatformWindow::new(title, width, height, Some(bg_pixel))
        .map_err(|e| RendererInitError::WindowCreation(e.to_string()))?;

    let win_width = window.width();
    let win_height = window.height();
    let line_height = config.line_height().unwrap_or(1.0);

    let mut renderer = CpuRenderer::try_new_with_line_height(
        config.font_family(),
        font_size,
        font_scale_multiplier,
        line_height,
        &theme,
        win_width,
        win_height,
        bold_is_bright,
        opacity,
    )
    .map_err(RendererInitError::Font)?;

    if let Some(nfs) = config.nerd_font_scale() {
        renderer.set_nerd_font_scale(nfs);
    }
    renderer.set_background(BackgroundSettings::from_config(config));

    log::info!(
        "Zero-C pure-Rust CPU software renderer initialized successfully ({}x{}).",
        win_width,
        win_height
    );

    Ok((window, renderer))
}
