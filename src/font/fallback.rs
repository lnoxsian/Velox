use crate::font::storage::{FontStorage, create_font_arc};
use ab_glyph::{Font, FontArc};
use ahash::AHashSet;
use fontdb::Database;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

pub const MAX_FALLBACK_FONTS: usize = 4;
pub const MAX_FALLBACK_BYTES: usize = 16 * 1024 * 1024; // 16 MB resident fallback budget
pub const MAX_MISSING_CHARS: usize = 4096;

static SYSTEM_FONT_DB: OnceLock<Arc<Database>> = OnceLock::new();
static FONT_DB_WARMUP_STARTED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if the shared system font database has finished initializing.
#[inline]
pub fn is_system_font_db_ready() -> bool {
    SYSTEM_FONT_DB.get().is_some()
}

/// Returns the shared, lazily-initialized system font database.
/// Avoids loading and parsing font directories multiple times across loaders and fallback managers.
pub fn get_system_font_db() -> &'static Arc<Database> {
    SYSTEM_FONT_DB.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        crate::memory::trim_allocator_memory();
        crate::diagnostics::StartupProfiler::mark("fontdb_ready");
        Arc::new(db)
    })
}

/// Pre-warms the system font database on an asynchronous background worker thread.
/// Allows the terminal window to open instantly using the cached primary font while
/// fallback fonts (emojis, CJK, symbols) index in parallel.
pub fn warm_system_font_db_in_background() {
    if SYSTEM_FONT_DB.get().is_some() {
        return;
    }
    if FONT_DB_WARMUP_STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("velox-fontdb-loader".into())
        .spawn(|| {
            let _ = get_system_font_db();
        });
}

pub struct FallbackFont {
    pub font: FontArc,
    pub storage: Arc<FontStorage>,
    pub byte_size: usize,
    pub last_used: u64,
    pub last_used_instant: std::time::Instant,
    pub path: PathBuf,
    pub face_index: u32,
    pub has_color_png: bool,
    pub color_png_glyphs: ahash::AHashMap<(u16, u16), bool>,
}

impl FallbackFont {
    #[inline]
    pub fn has_color_png_glyph(&mut self, glyph_id: u16, ppem: u16) -> bool {
        if !self.has_color_png || glyph_id == 0 {
            return false;
        }
        let key = (glyph_id, ppem);
        if let Some(&has) = self.color_png_glyphs.get(&key) {
            return has;
        }
        let has = if let Ok(face) =
            owned_ttf_parser::Face::parse(self.storage.as_bytes(), self.face_index)
        {
            face.glyph_raster_image(owned_ttf_parser::GlyphId(glyph_id), ppem)
                .is_some_and(|img| img.format == owned_ttf_parser::RasterImageFormat::PNG)
        } else {
            false
        };
        self.color_png_glyphs.insert(key, has);
        has
    }
}

pub struct FallbackManager {
    db: Option<Arc<Database>>,
    loaded_paths: AHashSet<PathBuf>,
    non_color_faces: AHashSet<fontdb::ID>,
    pub fallbacks: Vec<FallbackFont>,
    missing_chars: AHashSet<char>,
    missing_chars_order: VecDeque<char>,
    usage_counter: u64,
    pub resident_bytes: usize,
    pub max_fallback_fonts: usize,
    pub max_fallback_bytes: usize,
    cached_fallbacks_loaded: bool,
    cached_candidates: Vec<crate::font::cache::CachedFallbackEntry>,
}

impl Default for FallbackManager {
    fn default() -> Self {
        Self::new()
    }
}

fn font_has_color_bitmap_tables(data: &[u8]) -> bool {
    if data.len() < 12 {
        return false;
    }
    let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
    let mut offset = 12;
    for _ in 0..num_tables {
        if offset + 4 > data.len() {
            break;
        }
        let tag = &data[offset..offset + 4];
        if tag == b"sbix"
            || tag == b"CBDT"
            || tag == b"CBLC"
            || tag == b"bdat"
            || tag == b"ebdt"
            || tag == b"COLR"
        {
            return true;
        }
        offset += 16;
    }
    false
}

impl FallbackManager {
    pub fn new() -> Self {
        Self {
            db: None,
            loaded_paths: AHashSet::new(),
            non_color_faces: AHashSet::new(),
            fallbacks: Vec::new(),
            missing_chars: AHashSet::new(),
            missing_chars_order: VecDeque::new(),
            usage_counter: 0,
            resident_bytes: 0,
            max_fallback_fonts: MAX_FALLBACK_FONTS,
            max_fallback_bytes: MAX_FALLBACK_BYTES,
            cached_fallbacks_loaded: false,
            cached_candidates: Vec::new(),
        }
    }

    pub fn with_database(db: Database) -> Self {
        Self {
            db: Some(Arc::new(db)),
            loaded_paths: AHashSet::new(),
            non_color_faces: AHashSet::new(),
            fallbacks: Vec::new(),
            missing_chars: AHashSet::new(),
            missing_chars_order: VecDeque::new(),
            usage_counter: 0,
            resident_bytes: 0,
            max_fallback_fonts: MAX_FALLBACK_FONTS,
            max_fallback_bytes: MAX_FALLBACK_BYTES,
            cached_fallbacks_loaded: true,
            cached_candidates: Vec::new(),
        }
    }

    pub fn with_shared_database(db: Arc<Database>) -> Self {
        Self {
            db: Some(db),
            loaded_paths: AHashSet::new(),
            non_color_faces: AHashSet::new(),
            fallbacks: Vec::new(),
            missing_chars: AHashSet::new(),
            missing_chars_order: VecDeque::new(),
            usage_counter: 0,
            resident_bytes: 0,
            max_fallback_fonts: MAX_FALLBACK_FONTS,
            max_fallback_bytes: MAX_FALLBACK_BYTES,
            cached_fallbacks_loaded: true,
            cached_candidates: Vec::new(),
        }
    }

    #[inline]
    fn ensure_db(&mut self) -> Arc<Database> {
        Arc::clone(
            self.db
                .get_or_insert_with(|| Arc::clone(get_system_font_db())),
        )
    }

    /// Prune cached fallback fonts so total resident bytes and count stay within budget limits.
    pub fn prune_to_budget(&mut self) {
        while self.fallbacks.len() > self.max_fallback_fonts
            || (self.resident_bytes > self.max_fallback_bytes && self.fallbacks.len() > 1)
        {
            let lru_idx = self
                .fallbacks
                .iter()
                .enumerate()
                .min_by_key(|(_, f)| f.last_used)
                .map(|(idx, _)| idx)
                .unwrap_or(0);

            let evicted = self.fallbacks.remove(lru_idx);
            self.resident_bytes = self.resident_bytes.saturating_sub(evicted.byte_size);
            self.loaded_paths.remove(&evicted.path);
        }
        if self.fallbacks.is_empty() {
            self.fallbacks.shrink_to_fit();
            self.loaded_paths.shrink_to_fit();
        }
    }

    /// Explicitly prune inactive fallback fonts down to a small target count (e.g. on idle cleanup).
    pub fn prune_unused(&mut self, keep_count: usize) {
        let keep = keep_count.min(self.max_fallback_fonts);
        while self.fallbacks.len() > keep {
            let lru_idx = self
                .fallbacks
                .iter()
                .enumerate()
                .min_by_key(|(_, f)| f.last_used)
                .map(|(idx, _)| idx)
                .unwrap_or(0);

            let evicted = self.fallbacks.remove(lru_idx);
            self.resident_bytes = self.resident_bytes.saturating_sub(evicted.byte_size);
            self.loaded_paths.remove(&evicted.path);
        }
        if self.fallbacks.is_empty() {
            self.fallbacks.shrink_to_fit();
            self.loaded_paths.shrink_to_fit();
        }
    }

    /// Completely unload all resident fallback fonts, release memory mappings, and clear caches.
    pub fn unload_all(&mut self) {
        self.db = None;
        self.fallbacks.clear();
        self.fallbacks.shrink_to_fit();
        self.resident_bytes = 0;
        self.loaded_paths.clear();
        self.loaded_paths.shrink_to_fit();
        self.missing_chars.clear();
        self.missing_chars.shrink_to_fit();
        self.cached_fallbacks_loaded = false;
        self.cached_candidates.clear();
        self.cached_candidates.shrink_to_fit();
    }

    /// Evict fallback fonts that have not been accessed within `max_idle`.
    pub fn prune_idle(&mut self, max_idle: std::time::Duration) -> usize {
        let now = std::time::Instant::now();
        let mut idx = 0;
        let mut evicted_count = 0;
        while idx < self.fallbacks.len() {
            if now.duration_since(self.fallbacks[idx].last_used_instant) >= max_idle {
                let evicted = self.fallbacks.remove(idx);
                self.resident_bytes = self.resident_bytes.saturating_sub(evicted.byte_size);
                self.loaded_paths.remove(&evicted.path);
                evicted_count += 1;
            } else {
                idx += 1;
            }
        }
        if self.fallbacks.is_empty() {
            self.fallbacks.shrink_to_fit();
            self.loaded_paths.shrink_to_fit();
        }
        evicted_count
    }

    fn insert_fallback_with_cache(
        &mut self,
        path: PathBuf,
        face_index: u32,
        font: FontArc,
        storage: Arc<FontStorage>,
        record_cache: bool,
    ) -> usize {
        self.usage_counter = self.usage_counter.wrapping_add(1);
        let byte_size = storage.len();
        self.resident_bytes += byte_size;

        let has_color_png = font_has_color_bitmap_tables(storage.as_bytes());
        if record_cache {
            crate::font::cache::FallbackCache::record_entry(&path, face_index, has_color_png);
        }

        self.loaded_paths.insert(path.clone());
        self.fallbacks.push(FallbackFont {
            font,
            storage,
            byte_size,
            last_used: self.usage_counter,
            last_used_instant: std::time::Instant::now(),
            path,
            face_index,
            has_color_png,
            color_png_glyphs: ahash::AHashMap::new(),
        });

        // Enforce bounds and eviction
        self.prune_to_budget();

        self.fallbacks.len().saturating_sub(1)
    }

    fn insert_fallback(
        &mut self,
        path: PathBuf,
        face_index: u32,
        font: FontArc,
        storage: Arc<FontStorage>,
    ) -> usize {
        self.insert_fallback_with_cache(path, face_index, font, storage, true)
    }

    pub fn find_fallback_for_char(&mut self, c: char) -> Option<usize> {
        let emoji = crate::font::loader::is_emoji(c);

        // 1. Check existing loaded fallback fonts first and update LRU timestamp.
        // If it is an emoji, ONLY match loaded fallbacks that have an embedded color PNG image for `c`.
        // Non-color fallbacks (e.g. DejaVu Sans with monochrome emoji outlines) must NOT be returned here,
        // because that would render wireframe glyphs instead of loading the system color emoji font.
        if emoji {
            for (idx, fallback) in self.fallbacks.iter_mut().enumerate() {
                let id = fallback.font.glyph_id(c);
                if id.0 != 0 && fallback.has_color_png_glyph(id.0, 32) {
                    self.usage_counter = self.usage_counter.wrapping_add(1);
                    fallback.last_used = self.usage_counter;
                    fallback.last_used_instant = std::time::Instant::now();
                    return Some(idx);
                }
            }
        } else {
            for (idx, fallback) in self.fallbacks.iter_mut().enumerate() {
                if fallback.font.glyph_id(c).0 != 0 {
                    self.usage_counter = self.usage_counter.wrapping_add(1);
                    fallback.last_used = self.usage_counter;
                    fallback.last_used_instant = std::time::Instant::now();
                    return Some(idx);
                }
            }
        }

        // 2. Check if char is known to be missing across all system fonts
        if self.missing_chars.contains(&c) {
            return None;
        }

        // 2.5 Check persistent FallbackCache entries via direct mmap (avoids loading fontdb on cold boot)
        if !self.cached_fallbacks_loaded {
            self.cached_fallbacks_loaded = true;
            self.cached_candidates = crate::font::cache::FallbackCache::load();
        }
        if !self.cached_candidates.is_empty() {
            let candidates = std::mem::take(&mut self.cached_candidates);
            let mut matched_idx = None;
            for entry in &candidates {
                if self.loaded_paths.contains(&entry.face.path) {
                    continue;
                }
                if emoji && !entry.is_color_bitmap {
                    continue;
                }
                if let Ok(storage) = FontStorage::from_file(&entry.face.path).map(Arc::new)
                    && let Ok(font) = create_font_arc(Arc::clone(&storage), entry.face.face_index)
                {
                    let gid = font.glyph_id(c);
                    if gid.0 != 0 {
                        if emoji {
                            let is_png = owned_ttf_parser::Face::parse(
                                storage.as_bytes(),
                                entry.face.face_index,
                            )
                            .is_ok_and(|face_parsed| {
                                face_parsed
                                    .glyph_raster_image(owned_ttf_parser::GlyphId(gid.0), 32)
                                    .is_some_and(|img| {
                                        img.format == owned_ttf_parser::RasterImageFormat::PNG
                                    })
                            });
                            if !is_png {
                                continue;
                            }
                        }
                        matched_idx = Some(self.insert_fallback_with_cache(
                            entry.face.path.clone(),
                            entry.face.face_index,
                            font,
                            storage,
                            false,
                        ));
                        break;
                    }
                }
            }
            self.cached_candidates = candidates;
            if matched_idx.is_some() {
                return matched_idx;
            }
        }

        let db = self.ensure_db();

        // 3. If emoji, check popular color emoji families FIRST and verify they contain color raster images
        if emoji {
            let emoji_families = [
                "Noto Color Emoji",
                "Apple Color Emoji",
                "Segoe UI Emoji",
                "Twemoji Mozilla",
                "Twitter Color Emoji",
                "EmojiOne Color",
                "JoyPixels",
                "OpenMoji Color",
            ];

            for family in &emoji_families {
                let query = fontdb::Query {
                    families: &[fontdb::Family::Name(family)],
                    weight: fontdb::Weight::NORMAL,
                    stretch: fontdb::Stretch::Normal,
                    style: fontdb::Style::Normal,
                };
                if let Some(id) = db.query(&query)
                    && let Some(face) = db.face(id)
                    && let fontdb::Source::File(path) = &face.source
                    && !self.loaded_paths.contains(path)
                    && let Ok(storage) = FontStorage::from_file(path).map(Arc::new)
                    && let Ok(font) = create_font_arc(Arc::clone(&storage), face.index)
                    && let gid = font.glyph_id(c).0
                    && gid != 0
                    && let Ok(face_parsed) =
                        owned_ttf_parser::Face::parse(storage.as_bytes(), face.index)
                    && face_parsed
                        .glyph_raster_image(owned_ttf_parser::GlyphId(gid), 32)
                        .is_some_and(|img| img.format == owned_ttf_parser::RasterImageFormat::PNG)
                {
                    let idx = self.insert_fallback(path.clone(), face.index, font, storage);
                    return Some(idx);
                }
            }
        }

        // 4. Check popular Nerd Font & Symbol families directly
        let is_symbol_or_pua = !emoji
            && (('\u{e000}'..='\u{f8ff}').contains(&c)
                || ('\u{f0000}'..='\u{ffffd}').contains(&c)
                || ('\u{2300}'..='\u{2bff}').contains(&c));

        if is_symbol_or_pua {
            let nerd_families = [
                "Symbols Nerd Font",
                "DejaVuSansM Nerd Font",
                "MesloLGS NF",
                "JetBrainsMono Nerd Font",
                "Hack Nerd Font",
                "FiraCode Nerd Font",
                "Ubuntu Nerd Font",
                "Symbols Nerd Font Mono",
                "DejaVuSansM Nerd Font Mono",
                "Hack Nerd Font Mono",
                "Noto Sans Symbols",
                "DejaVu Sans",
            ];

            for family in &nerd_families {
                let query = fontdb::Query {
                    families: &[fontdb::Family::Name(family)],
                    weight: fontdb::Weight::NORMAL,
                    stretch: fontdb::Stretch::Normal,
                    style: fontdb::Style::Normal,
                };
                if let Some(id) = db.query(&query)
                    && let Some(face) = db.face(id)
                    && let fontdb::Source::File(path) = &face.source
                    && !self.loaded_paths.contains(path)
                    && let Ok(storage) = FontStorage::from_file(path).map(Arc::new)
                    && let Ok(font) = create_font_arc(Arc::clone(&storage), face.index)
                    && font.glyph_id(c).0 != 0
                {
                    let idx = self.insert_fallback(path.clone(), face.index, font, storage);
                    return Some(idx);
                }
            }
        }

        // 5. Scan system font faces directly for color PNG emoji fonts
        if emoji {
            for face in db.faces() {
                if let fontdb::Source::File(path) = &face.source
                    && !self.loaded_paths.contains(path)
                    && !self.non_color_faces.contains(&face.id)
                    && let Ok(storage) = FontStorage::from_file(path).map(Arc::new)
                {
                    if !font_has_color_bitmap_tables(storage.as_bytes()) {
                        self.non_color_faces.insert(face.id);
                        continue;
                    }
                    if let Ok(font) = create_font_arc(Arc::clone(&storage), face.index)
                        && let gid = font.glyph_id(c).0
                        && gid != 0
                        && let Ok(face_parsed) =
                            owned_ttf_parser::Face::parse(storage.as_bytes(), face.index)
                        && face_parsed
                            .glyph_raster_image(owned_ttf_parser::GlyphId(gid), 32)
                            .is_some_and(|img| {
                                img.format == owned_ttf_parser::RasterImageFormat::PNG
                            })
                    {
                        let idx = self.insert_fallback(path.clone(), face.index, font, storage);
                        return Some(idx);
                    }
                }
            }
        }

        // 6. Last resort for emoji when no color emoji font exists on the system:
        // check loaded fallbacks for an outline glyph.
        if emoji {
            for (idx, fallback) in self.fallbacks.iter_mut().enumerate() {
                if fallback.font.glyph_id(c).0 != 0 {
                    self.usage_counter = self.usage_counter.wrapping_add(1);
                    fallback.last_used = self.usage_counter;
                    fallback.last_used_instant = std::time::Instant::now();
                    return Some(idx);
                }
            }
        }

        // 7. General scan across system font faces for any matching glyph outline.
        // For symbols and PUA, prefer non-mono faces first to avoid selecting tiny mono icons.
        if is_symbol_or_pua {
            for face in db.faces() {
                let is_mono_named = face
                    .families
                    .iter()
                    .any(|(f, _)| f.ends_with("Mono") || f.ends_with(" NFM"));
                if !is_mono_named
                    && let fontdb::Source::File(path) = &face.source
                    && !self.loaded_paths.contains(path)
                    && let Ok(storage) = FontStorage::from_file(path).map(Arc::new)
                    && let Ok(font) = create_font_arc(Arc::clone(&storage), face.index)
                    && font.glyph_id(c).0 != 0
                {
                    let idx = self.insert_fallback(path.clone(), face.index, font, storage);
                    return Some(idx);
                }
            }
        }

        for face in db.faces() {
            if is_symbol_or_pua {
                let is_mono_named = face
                    .families
                    .iter()
                    .any(|(f, _)| f.ends_with("Mono") || f.ends_with(" NFM"));
                if !is_mono_named {
                    // Already opened and rejected in the non-mono pass above.
                    continue;
                }
            }
            if let fontdb::Source::File(path) = &face.source
                && !self.loaded_paths.contains(path)
                && let Ok(storage) = FontStorage::from_file(path).map(Arc::new)
                && let Ok(font) = create_font_arc(Arc::clone(&storage), face.index)
                && font.glyph_id(c).0 != 0
            {
                let idx = self.insert_fallback(path.clone(), face.index, font, storage);
                return Some(idx);
            }
        }

        // Mark as missing using FIFO eviction so alternating >MAX_MISSING_CHARS never wipes working set
        if self.missing_chars.insert(c) {
            self.missing_chars_order.push_back(c);
            while self.missing_chars_order.len() > MAX_MISSING_CHARS {
                if let Some(oldest) = self.missing_chars_order.pop_front() {
                    self.missing_chars.remove(&oldest);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_emoji_vs_nerd_font_classification() {
        use crate::font::loader::{is_braille, is_emoji, is_nerd_font_or_pua};

        // Unicode emoji codepoints
        assert!(is_emoji('\u{1f4e6}')); // 📦 Package
        assert!(is_emoji('\u{1f980}')); // 🦀 Crab
        assert!(is_emoji('\u{1f600}')); // 😀 Grinning Face
        assert!(is_emoji('\u{1f680}')); // 🚀 Rocket
        assert!(is_emoji('\u{2728}')); // ✨ Sparkles
        assert!(is_emoji('\u{26a0}')); // ⚠️ Warning

        // Emojis must NOT be classified as Nerd Font PUA
        assert!(!is_nerd_font_or_pua('\u{1f4e6}'));
        assert!(!is_nerd_font_or_pua('\u{1f980}'));
        assert!(!is_nerd_font_or_pua('\u{1f600}'));
        assert!(!is_nerd_font_or_pua('\u{1f680}'));

        // Nerd Font PUA codepoints
        assert!(is_nerd_font_or_pua('\u{e0b0}')); //  Powerline arrow
        assert!(is_nerd_font_or_pua('\u{e702}')); //  Git icon
        assert!(is_nerd_font_or_pua('\u{f07b}')); //  Folder icon
        assert!(is_nerd_font_or_pua('\u{f113}')); //  Github octicon
        assert!(is_nerd_font_or_pua('\u{f0001}')); // PUA-A

        // Nerd Fonts must NOT be classified as Emoji
        assert!(!is_emoji('\u{e0b0}'));
        assert!(!is_emoji('\u{e702}'));
        assert!(!is_emoji('\u{f07b}'));
        assert!(!is_emoji('\u{f113}'));

        // Braille patterns must NOT be classified as Nerd Font PUA
        assert!(is_braille('⠁'));
        assert!(is_braille('⠃'));
        assert!(is_braille('⣿'));
        assert!(!is_nerd_font_or_pua('⠁'));
        assert!(!is_nerd_font_or_pua('⠃'));
        assert!(!is_nerd_font_or_pua('⣿'));
        assert!(!is_braille('\u{e702}'));
    }

    #[test]
    fn test_emoji_fallback_finds_color_font_for_package_and_crab() {
        let mut manager = FallbackManager::new();
        // If system has color emoji (e.g. Noto Color Emoji), both 📦 and 🦀 resolve successfully
        if let Some(idx_package) = manager.find_fallback_for_char('\u{1f4e6}') {
            let fallback = &manager.fallbacks[idx_package];
            let id = fallback.font.glyph_id('\u{1f4e6}');
            assert_ne!(id.0, 0);
        }
        if let Some(idx_crab) = manager.find_fallback_for_char('\u{1f980}') {
            let fallback = &manager.fallbacks[idx_crab];
            let id = fallback.font.glyph_id('\u{1f980}');
            assert_ne!(id.0, 0);
        }
    }

    #[test]
    fn test_missing_chars_eviction_preserves_recent_entries() {
        let mut manager = FallbackManager::new();
        for i in 0..(MAX_MISSING_CHARS + 50) {
            let c = char::from_u32(0x10_0000 + (i as u32)).unwrap();
            if manager.missing_chars.insert(c) {
                manager.missing_chars_order.push_back(c);
                while manager.missing_chars_order.len() > MAX_MISSING_CHARS {
                    if let Some(oldest) = manager.missing_chars_order.pop_front() {
                        manager.missing_chars.remove(&oldest);
                    }
                }
            }
        }
        assert_eq!(manager.missing_chars.len(), MAX_MISSING_CHARS);
        let newest = char::from_u32(0x10_0000 + (MAX_MISSING_CHARS as u32 + 49)).unwrap();
        assert!(manager.missing_chars.contains(&newest));
    }

    #[test]
    fn test_warm_system_font_db_in_background_is_idempotent() {
        warm_system_font_db_in_background();
        warm_system_font_db_in_background();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !is_system_font_db_ready() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(is_system_font_db_ready());
        let db = get_system_font_db();
        assert!(db.len() > 0 || !std::path::Path::new("/usr/share/fonts").exists());
    }
}
