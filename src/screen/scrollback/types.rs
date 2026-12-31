use crate::screen::cell::{Cell, Color};
use serde::{Deserialize, Serialize};

pub const SCROLLBACK_CHUNK_ROWS: usize = 512;
pub const CHUNK_CACHE_CAPACITY: usize = 4;
pub const MAX_CONSECUTIVE_FLUSH_FAILURES: usize = 3;
pub const MAX_SERIALIZED_CHUNK_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PENDING_CHUNK_ROWS: usize = SCROLLBACK_CHUNK_ROWS * 2;
pub const FALLBACK_IN_MEMORY_LIMIT: usize = 2000;

#[derive(Debug)]
pub enum ScrollbackError {
    /// Temporary file creation failed
    TempfileCreation(std::io::Error),
    /// File seek operation failed
    Seek { offset: u64, source: std::io::Error },
    /// File write operation failed
    Write {
        bytes: usize,
        source: std::io::Error,
    },
    /// File read operation failed
    Read {
        offset: u64,
        bytes: usize,
        source: std::io::Error,
    },
    /// Chunk bincode serialization failed
    Serialization(bincode::Error),
    /// Chunk bincode deserialization failed
    Deserialization(bincode::Error),
    /// Serialized chunk size is zero or exceeds maximum allowed size
    OversizedChunk { size: usize, max: usize },
    /// Corrupted chunk metadata
    CorruptedMetadata(String),
    /// Storage file lock/borrow conflict
    BorrowConflict,
}

impl std::fmt::Display for ScrollbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TempfileCreation(e) => {
                write!(f, "Failed to create temporary scrollback file: {}", e)
            }
            Self::Seek { offset, source } => {
                write!(f, "Scrollback seek failed at offset {}: {}", offset, source)
            }
            Self::Write { bytes, source } => {
                write!(f, "Scrollback write failed ({} bytes): {}", bytes, source)
            }
            Self::Read {
                offset,
                bytes,
                source,
            } => write!(
                f,
                "Scrollback read failed ({} bytes at offset {}): {}",
                bytes, offset, source
            ),
            Self::Serialization(e) => write!(f, "Scrollback chunk serialization failed: {}", e),
            Self::Deserialization(e) => {
                write!(f, "Scrollback chunk deserialization failed: {}", e)
            }
            Self::OversizedChunk { size, max } => write!(
                f,
                "Scrollback chunk size {} exceeds maximum allowed limit {}",
                size, max
            ),
            Self::CorruptedMetadata(msg) => write!(f, "Scrollback metadata corruption: {}", msg),
            Self::BorrowConflict => write!(f, "Scrollback file buffer borrow conflict"),
        }
    }
}

impl std::error::Error for ScrollbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TempfileCreation(e)
            | Self::Seek { source: e, .. }
            | Self::Write { source: e, .. }
            | Self::Read { source: e, .. } => Some(e),
            Self::Serialization(e) | Self::Deserialization(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceState {
    Active,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
}

impl std::ops::Deref for Row {
    type Target = Vec<Cell>;
    fn deref(&self) -> &Self::Target {
        &self.cells
    }
}

impl std::ops::DerefMut for Row {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.cells
    }
}

pub const ROW_LEN_MASK: u32 = 0x7fff_ffff;
pub const ROW_WRAPPED_BIT: u32 = 0x8000_0000;

/// Compact 8-byte scrollback row metadata with `wrapped` packed into the MSB of `len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowMeta {
    pub start: u32,
    len_and_wrapped: u32,
}

impl RowMeta {
    #[inline(always)]
    pub const fn new(start: u32, len: u32, wrapped: bool) -> Self {
        let len_and_wrapped = (len & ROW_LEN_MASK) | if wrapped { ROW_WRAPPED_BIT } else { 0 };
        Self {
            start,
            len_and_wrapped,
        }
    }

    #[inline(always)]
    pub const fn len(self) -> u32 {
        self.len_and_wrapped & ROW_LEN_MASK
    }

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub const fn wrapped(self) -> bool {
        (self.len_and_wrapped & ROW_WRAPPED_BIT) != 0
    }
}

/// Contiguous memory storage for a chunk of serialized scrollback rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub cells: Vec<Cell>,
    pub rows: Vec<RowMeta>,
}

impl Chunk {
    pub fn new() -> Self {
        Self {
            cells: Vec::with_capacity(SCROLLBACK_CHUNK_ROWS * 80),
            rows: Vec::with_capacity(SCROLLBACK_CHUNK_ROWS),
        }
    }

    /// Creates a zero-capacity chunk without upfront heap allocation.
    pub fn empty() -> Self {
        Self {
            cells: Vec::new(),
            rows: Vec::new(),
        }
    }

    pub fn push_row(&mut self, cells: &[Cell], wrapped: bool) {
        let Ok(start) = u32::try_from(self.cells.len()) else {
            return;
        };
        let Ok(len) = u32::try_from(cells.len()) else {
            return;
        };
        if len > ROW_LEN_MASK || start.checked_add(len).is_none() {
            return;
        }
        self.cells.extend_from_slice(cells);
        self.rows.push(RowMeta::new(start, len, wrapped));
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn clear(&mut self) {
        self.cells.clear();
        self.rows.clear();
    }

    /// Approximate heap memory footprint of this chunk's backing buffers in bytes.
    #[inline(always)]
    pub fn heap_bytes(&self) -> usize {
        self.cells
            .capacity()
            .saturating_mul(std::mem::size_of::<Cell>())
            .saturating_add(
                self.rows
                    .capacity()
                    .saturating_mul(std::mem::size_of::<RowMeta>()),
            )
    }

    #[inline(always)]
    pub fn get_row_view(&self, row_offset: usize) -> Option<(&[Cell], bool)> {
        let meta = self.rows.get(row_offset)?;
        let start = meta.start as usize;
        let len = meta.len() as usize;
        let end = start.checked_add(len)?;
        if start > self.cells.len() || end > self.cells.len() {
            return None;
        }
        Some((&self.cells[start..end], meta.wrapped()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkIndex {
    pub first_line: u64,
    pub line_count: u32,
    pub file_offset: u64,
    pub byte_len: u32,
}

#[inline(always)]
pub fn trim_trailing_blank_cells(cells: &[Cell], default_bg: Option<Color>) -> &[Cell] {
    let mut len = cells.len();
    if let Some(bg) = default_bg {
        while len > 0 && cells[len - 1].is_blank_with_bg(bg) {
            len -= 1;
        }
    } else {
        while len > 0
            && cells[len - 1].character == ' '
            && cells[len - 1].flags.is_empty()
            && cells[len - 1].underline_color.is_none()
        {
            len -= 1;
        }
    }
    &cells[..len]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_row_meta_packed_is_8_bytes_and_roundtrips() {
        assert_eq!(std::mem::size_of::<RowMeta>(), 8);
        let unwrapped = RowMeta::new(12, 80, false);
        assert_eq!(unwrapped.start, 12);
        assert_eq!(unwrapped.len(), 80);
        assert!(!unwrapped.wrapped());

        let wrapped = RowMeta::new(100, 1024, true);
        assert_eq!(wrapped.start, 100);
        assert_eq!(wrapped.len(), 1024);
        assert!(wrapped.wrapped());

        let empty = RowMeta::new(0, 0, true);
        assert!(empty.is_empty());
        assert!(empty.wrapped());
    }
}
