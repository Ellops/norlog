//! On-flash binary layout constants for sector headers, record headers, and commit trailers.

use crate::crc::{crc32c, crc32c_update};

/// 4-byte sector header magic (`"FLG2"`; format 2 checksums the whole record header).
pub const SECTOR_MAGIC: [u8; 4] = *b"FLG2";
/// Aligned sector header size in bytes.
pub const SECTOR_HEADER_LEN: usize = 16;
/// Aligned record header size in bytes (`tag: [u8; 2] | len: u16 | seq: u64 | crc32c: u32`).
pub const RECORD_HEADER_LEN: usize = 16;
/// Tag that starts every record header. Neither byte is `0x00` or `0xFF`, so a record header
/// never starts with an erased or a zeroed word.
pub const RECORD_TAG: [u8; 2] = *b"RL";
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
    /// CRC-32C over the tag, length and sequence number (header bytes `0..12`) and the payload.
    pub crc: u32,
}

impl RecordHeader {
    /// Builds the header for `payload`, or `None` if it is longer than `u16::MAX` bytes.
    #[must_use]
    pub fn new(seq: u64, payload: &[u8]) -> Option<Self> {
        let len = u16::try_from(payload.len()).ok()?;
        let prefix = Self::prefix(seq, len);
        Some(Self {
            seq,
            len,
            crc: record_crc(&prefix, payload),
        })
    }

    /// Serializes a 16-byte record header.
    #[must_use]
    pub fn encode(self) -> [u8; RECORD_HEADER_LEN] {
        let mut buf = [0u8; RECORD_HEADER_LEN];
        buf[0..12].copy_from_slice(&Self::prefix(self.seq, self.len));
        buf[12..16].copy_from_slice(&self.crc.to_le_bytes());
        buf
    }

    /// Returns `true` when `payload` matches this header's CRC, which also covers the tag,
    /// length and sequence number, so a damaged record number or length is rejected too.
    #[must_use]
    pub fn matches(&self, payload: &[u8]) -> bool {
        usize::from(self.len) == payload.len()
            && record_crc(&Self::prefix(self.seq, self.len), payload) == self.crc
    }

    fn prefix(seq: u64, len: u16) -> [u8; 12] {
        let mut buf = [0u8; 12];
        buf[0..2].copy_from_slice(&RECORD_TAG);
        buf[2..4].copy_from_slice(&len.to_le_bytes());
        buf[4..12].copy_from_slice(&seq.to_le_bytes());
        buf
    }

    /// Returns `true` when all 16 bytes are `0xFF` (unwritten erased flash tail).
    #[must_use]
    pub fn is_erased(buf: &[u8; RECORD_HEADER_LEN]) -> bool {
        buf.iter().all(|&b| b == 0xFF)
    }

    /// Decodes a record header, or `None` if it does not start with [`RECORD_TAG`].
    /// The fields are only trustworthy once [`matches`](Self::matches) accepts the payload.
    #[must_use]
    pub fn decode(buf: &[u8; RECORD_HEADER_LEN]) -> Option<Self> {
        if buf[0..2] != RECORD_TAG {
            return None;
        }
        Some(Self {
            len: u16::from_le_bytes([buf[2], buf[3]]),
            seq: u64::from_le_bytes([
                buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
            ]),
            crc: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

fn record_crc(prefix: &[u8; 12], payload: &[u8]) -> u32 {
    crc32c_update(crc32c_update(0xFFFF_FFFF, prefix), payload) ^ 0xFFFF_FFFF
}
