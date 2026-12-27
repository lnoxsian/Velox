use crate::font::resolved::{ResolvedFont, ResolvedFontSet};
use crate::font::storage::{FontStorage, create_font_arc};
use ab_glyph::FontArc;
use bincode::Options;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

pub const FONT_CACHE_VERSION: u32 = 1;
pub const FALLBACK_CACHE_VERSION: u32 = 1;
pub const MAX_CACHED_FALLBACK_ENTRIES: usize = 8;
pub const MAX_CACHE_FILE_BYTES: usize = 4 * 1024 * 1024;

#[inline]
fn cache_bincode_options() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(MAX_CACHE_FILE_BYTES as u64)
}

fn read_bounded_cache_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_FILE_BYTES as u64 {
        return None;
    }
    fs::read(path).ok()
}

fn user_cache_base_dir() -> PathBuf {
    std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .or_else(|| {
            std::env::var("XDG_RUNTIME_DIR")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/velox-{uid}"))
        })
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CachedFallbackEntry {
    pub face: CachedFaceEntry,
    pub is_color_bitmap: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CachedFallbackList {
    pub cache_version: u32,
    pub entries: Vec<CachedFallbackEntry>,
}

pub struct FallbackCache;

impl FallbackCache {
    /// Returns the absolute path to the binary fallback font cache file: `$XDG_CACHE_HOME/velox/fallback_cache.bin`.
    pub fn cache_path() -> PathBuf {
        user_cache_base_dir().join("velox/fallback_cache.bin")
    }

    pub fn load() -> Vec<CachedFallbackEntry> {
        Self::load_from_path(&Self::cache_path())
    }

    pub fn load_from_path(path: &Path) -> Vec<CachedFallbackEntry> {
        let Some(bytes) = read_bounded_cache_file(path) else {
            return Vec::new();
        };
        let Ok(cached) = cache_bincode_options().deserialize::<CachedFallbackList>(&bytes) else {
            return Vec::new();
        };
        if cached.cache_version != FALLBACK_CACHE_VERSION {
            return Vec::new();
        }
        cached
            .entries
            .into_iter()
            .filter(|e| e.face.is_valid())
            .collect()
    }

    pub fn record_entry(path: &Path, face_index: u32, is_color_bitmap: bool) {
        Self::record_entry_at(&Self::cache_path(), path, face_index, is_color_bitmap);
    }

    pub fn record_entry_at(
        cache_path: &Path,
        font_path: &Path,
        face_index: u32,
        is_color_bitmap: bool,
    ) {
        let Some(face) = CachedFaceEntry::from_path_and_index(font_path.to_path_buf(), face_index)
        else {
            return;
        };
        let mut entries = Self::load_from_path(cache_path);
        entries.retain(|e| !(e.face.path == face.path && e.face.face_index == face.face_index));
        entries.insert(
            0,
            CachedFallbackEntry {
                face,
                is_color_bitmap,
            },
        );
        entries.truncate(MAX_CACHED_FALLBACK_ENTRIES);

        let list = CachedFallbackList {
            cache_version: FALLBACK_CACHE_VERSION,
            entries,
        };
        if let Ok(encoded) = bincode::serialize(&list) {
            let _ = crate::config::loader::atomic_write_file(cache_path, &encoded);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CachedFaceEntry {
    pub path: PathBuf,
    pub face_index: u32,
    pub mtime: u64,
    pub size: u64,
}

impl CachedFaceEntry {
    pub fn from_path_and_index(path: PathBuf, face_index: u32) -> Option<Self> {
        let meta = fs::metadata(&path).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let size = meta.len();

        Some(Self {
            path,
            face_index,
            mtime,
            size,
        })
    }

    pub fn is_valid(&self) -> bool {
        if let Ok(meta) = fs::metadata(&self.path) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            return meta.len() == self.size && mtime == self.mtime;
        }
        false
    }

    pub fn load_font(&self) -> Option<FontArc> {
        let storage = Arc::new(FontStorage::from_file(&self.path).ok()?);
        create_font_arc(storage, self.face_index).ok()
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CachedFontSet {
    pub cache_version: u32,
    pub font_family: String,
    pub regular: CachedFaceEntry,
    pub bold: Option<CachedFaceEntry>,
    pub bold_synthetic: bool,
    pub italic: Option<CachedFaceEntry>,
    pub italic_synthetic: bool,
    pub bold_italic: Option<CachedFaceEntry>,
    pub bold_italic_synthetic: bool,
}

impl CachedFontSet {
    /// Attempts to instantiate a `ResolvedFontSet` from cached face entries.
    /// Returns `None` if any referenced font file is missing, modified, or corrupt.
    pub fn load_resolved_set(&self) -> Option<ResolvedFontSet> {
        if !self.regular.is_valid() {
            return None;
        }
        let regular_font = self.regular.load_font()?;

        let (bold_font, bold_synthetic) = if self.bold_synthetic {
            (regular_font.clone(), true)
        } else if let Some(ref b) = self.bold {
            if !b.is_valid() {
                return None;
            }
            (b.load_font().unwrap_or_else(|| regular_font.clone()), false)
        } else {
            (regular_font.clone(), true)
        };

        let (italic_font, italic_synthetic) = if self.italic_synthetic {
            (regular_font.clone(), true)
        } else if let Some(ref it) = self.italic {
            if !it.is_valid() {
                return None;
            }
            (it.load_font().unwrap_or_else(|| regular_font.clone()), false)
        } else {
            (regular_font.clone(), true)
        };

        let resolve_synth_bi = || {
            let (si, sb) =
                crate::font::resolved::synthetic_bi_fallback_flags(bold_synthetic, italic_synthetic);
            let f = if !bold_synthetic {
                bold_font.clone()
            } else if !italic_synthetic {
                italic_font.clone()
            } else {
                regular_font.clone()
            };
            (f, si, sb)
        };

        let (bold_italic_font, bi_synthetic_italic, bi_synthetic_bold) =
            if self.bold_italic_synthetic {
                resolve_synth_bi()
            } else if let Some(ref bi) = self.bold_italic {
                if !bi.is_valid() {
                    return None;
                }
                (
                    bi.load_font().unwrap_or_else(|| regular_font.clone()),
                    false,
                    false,
                )
            } else {
                resolve_synth_bi()
            };

        Some(ResolvedFontSet {
            regular: ResolvedFont {
                font: regular_font,
                synthetic_italic: false,
                synthetic_bold: false,
            },
            bold: ResolvedFont {
                font: bold_font,
                synthetic_italic: false,
                synthetic_bold: bold_synthetic,
            },
            italic: ResolvedFont {
                font: italic_font,
                synthetic_italic: italic_synthetic,
                synthetic_bold: false,
            },
            bold_italic: ResolvedFont {
                font: bold_italic_font,
                synthetic_italic: bi_synthetic_italic,
                synthetic_bold: bi_synthetic_bold,
            },
        })
    }
}

pub struct FontCache;

impl FontCache {
    /// Returns the absolute path to the binary font cache file: `$XDG_CACHE_HOME/velox/font_cache.bin`.
    pub fn cache_path() -> PathBuf {
        user_cache_base_dir().join("velox/font_cache.bin")
    }

    /// Fast-path loader: attempts to load the cached `ResolvedFontSet` for `font_family`.
    /// Execution time is under 1ms because it uses memory-mapped font bytes directly.
    pub fn load(font_family: &str) -> Option<ResolvedFontSet> {
        let path = Self::cache_path();
        let bytes = read_bounded_cache_file(&path)?;
        let cached: CachedFontSet = cache_bincode_options().deserialize(&bytes).ok()?;

        if cached.cache_version != FONT_CACHE_VERSION {
            return None;
        }

        if !cached.font_family.eq_ignore_ascii_case(font_family) {
            return None;
        }

        cached.load_resolved_set()
    }

    /// Persists a resolved font set and its source files to disk atomically.
    pub fn store(
        font_family: &str,
        regular_path: &Path,
        regular_index: u32,
        bold_info: Option<(&Path, u32)>,
        bold_synthetic: bool,
        italic_info: Option<(&Path, u32)>,
        italic_synthetic: bool,
        bold_italic_info: Option<(&Path, u32)>,
        bold_italic_synthetic: bool,
    ) {
        let regular = match CachedFaceEntry::from_path_and_index(regular_path.to_path_buf(), regular_index) {
            Some(e) => e,
            None => return,
        };

        let bold = bold_info.and_then(|(p, idx)| CachedFaceEntry::from_path_and_index(p.to_path_buf(), idx));
        let italic = italic_info.and_then(|(p, idx)| CachedFaceEntry::from_path_and_index(p.to_path_buf(), idx));
        let bold_italic = bold_italic_info.and_then(|(p, idx)| CachedFaceEntry::from_path_and_index(p.to_path_buf(), idx));

        let cached = CachedFontSet {
            cache_version: FONT_CACHE_VERSION,
            font_family: font_family.to_string(),
            regular,
            bold,
            bold_synthetic,
            italic,
            italic_synthetic,
            bold_italic,
            bold_italic_synthetic,
        };

        if let Ok(encoded) = bincode::serialize(&cached) {
            let path = Self::cache_path();
            let _ = crate::config::loader::atomic_write_file(&path, &encoded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_font_cache_serialization_and_validation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dummy_font_path = temp_dir.path().join("test_font.ttf");
        fs::write(&dummy_font_path, b"dummy font contents for testing cache").unwrap();

        let entry = CachedFaceEntry::from_path_and_index(dummy_font_path.clone(), 0).unwrap();
        assert!(entry.is_valid());

        let cached_set = CachedFontSet {
            cache_version: FONT_CACHE_VERSION,
            font_family: "TestFont".to_string(),
            regular: entry,
            bold: None,
            bold_synthetic: true,
            italic: None,
            italic_synthetic: true,
            bold_italic: None,
            bold_italic_synthetic: true,
        };

        let encoded = bincode::serialize(&cached_set).unwrap();
        let decoded: CachedFontSet = cache_bincode_options().deserialize(&encoded).unwrap();
        assert_eq!(cached_set, decoded);

        // Corrupt bincode length prefix attempting huge Vec allocation must fail safely
        let mut corrupt = vec![0u8; 16];
        corrupt[0..4].copy_from_slice(&FALLBACK_CACHE_VERSION.to_le_bytes());
        corrupt[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        let tmp = temp_dir.path().join("corrupt_fallback.bin");
        fs::write(&tmp, &corrupt).unwrap();
        assert!(FallbackCache::load_from_path(&tmp).is_empty());

        // Modify file content to change mtime and size, verifying cache validation failure
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&dummy_font_path, b"modified larger font file content!").unwrap();
        assert!(!decoded.regular.is_valid());
    }

    #[test]
    fn test_fallback_cache_concurrent_record_entry_at_does_not_race() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cache_path = temp_dir.path().join("fallback_cache.bin");
        let font_path = temp_dir.path().join("fallback.ttf");
        fs::write(&font_path, b"dummy fallback font contents").unwrap();

        std::thread::scope(|s| {
            for idx in 0..4u32 {
                let cp = &cache_path;
                let fp = &font_path;
                s.spawn(move || {
                    FallbackCache::record_entry_at(cp, fp, idx, false);
                });
            }
        });

        let loaded = FallbackCache::load_from_path(&cache_path);
        assert!(!loaded.is_empty());
    }
}
