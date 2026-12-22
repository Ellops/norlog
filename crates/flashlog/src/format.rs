//! On-flash binary layout constants for sector headers, record headers, and commit trailers.

use crate::crc::crc32c;

/// 4-byte sector header magic (`"FLG1"`).
pub const SECTOR_MAGIC: [u8; 4] = *b"FLG1";
/// Aligned sector header size in bytes.
pub const SECTOR_HEADER_LEN: usize = 16;
/// Aligned record header size in bytes (`seq: u64 | len: u16 | flags: u16 | crc32c: u32`).
pub const RECORD_HEADER_LEN: usize = 16;
/// Commit marker written strictly *after* payload bytes so torn writes never look committed.
pub const COMMIT_MARKER: [u8; 4] = [0xA5, 0x5A, 0x3C, 0xC3];
/// Commit trailer length in bytes.
pub const COMMIT_LEN: usize = 4;
/// Alignment unit in bytes for all record slots.
pub const ALIGN: usize = 4;

/// Rounds `len` up to a multiple of [`ALIGN`] (4 bytes).
#[must_use]
pub const fn align_up(len: usize) -> usize {
    (len + (ALIGN - 1)) & !(ALIGN - 1)
}

/// Total flash slot bytes consumed by a record with `payload_len` bytes.
#[must_use]
pub const fn record_slot_len(payload_len: usize) -> usize {
    RECORD_HEADER_LEN + align_up(payload_len) + COMMIT_LEN
}

/// Parsed valid sector header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorHeader {
    /// Strictly increasing sector generation counter.
    pub generation: u32,
    /// Sector index where this header was written.
    pub sector_idx: u16,
}

impl SectorHeader {
    /// Serializes a 16-byte CRC-protected sector header.
    #[must_use]
    pub fn encode(self) -> [u8; SECTOR_HEADER_LEN] {
        let mut buf = [0u8; SECTOR_HEADER_LEN];
        buf[0..4].copy_from_slice(&SECTOR_MAGIC);
        buf[4..8].copy_from_slice(&self.generation.to_le_bytes());
        buf[8..10].copy_from_slice(&self.sector_idx.to_le_bytes());
        buf[10..12].copy_from_slice(&0u16.to_le_bytes());
        let crc = crc32c(&buf[0..12]);
        buf[12..16].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Validates magic, sector index, and CRC-32C. Returns `None` if erased or corrupt.
    #[must_use]
    pub fn decode(buf: &[u8; SECTOR_HEADER_LEN], expected_sector: u16) -> Option<Self> {
        if buf[0..4] != SECTOR_MAGIC {
            return None;
        }
        let expected_crc = crc32c(&buf[0..12]);
        let stored_crc = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if expected_crc != stored_crc {
            return None;
        }
        let generation = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let sector_idx = u16::from_le_bytes([buf[8], buf[9]]);
        if sector_idx != expected_sector {
            return None;
        }
        Some(Self {
            generation,
            sector_idx,
        })
    }
}

/// Parsed record header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    /// Monotonic 1-based record sequence number.
    pub seq: u64,
    /// Exact payload length (excluding alignment padding).
    pub len: u16,
    /// Reserved flags (`0` in v1).
    pub flags: u16,
    /// CRC-32C of the exact `len`-byte payload.
    pub payload_crc: u32,
}

impl RecordHeader {
    /// Serializes a 16-byte record header.
    #[must_use]
    pub fn encode(self) -> [u8; RECORD_HEADER_LEN] {
        let mut buf = [0u8; RECORD_HEADER_LEN];
        buf[0..8].copy_from_slice(&self.seq.to_le_bytes());
        buf[8..10].copy_from_slice(&self.len.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12..16].copy_from_slice(&self.payload_crc.to_le_bytes());
        buf
    }

    /// Returns `true` when all 16 bytes are `0xFF` (unwritten erased flash tail).
    #[must_use]
    pub fn is_erased(buf: &[u8; RECORD_HEADER_LEN]) -> bool {
        buf.iter().all(|&b| b == 0xFF)
    }

    /// Decodes a non-erased record header.
    #[must_use]
    pub fn decode(buf: &[u8; RECORD_HEADER_LEN]) -> Self {
        Self {
            seq: u64::from_le_bytes([
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
            ]),
            len: u16::from_le_bytes([buf[8], buf[9]]),
            flags: u16::from_le_bytes([buf[10], buf[11]]),
            payload_crc: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        }
    }
}
