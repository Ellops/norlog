//! In-memory NOR flash for tests: a strict simulator and one that loses power on command.
//!
//! Both implement the `embedded-storage` traits, like the drivers of real chips.

use core::fmt;

use embedded_storage::nor_flash::{
    check_erase, check_read, check_write, ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError,
    NorFlashErrorKind, ReadNorFlash,
};

/// Errors of the simulated flash parts [`MemFlash`] and [`FaultingFlash`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    /// Offset or slice length exceeded flash bounds.
    OutOfBounds,
    /// Offset or length is not a multiple of the read, write or erase size.
    Unaligned,
    /// Attempted a `0 -> 1` bit transition without erasing the sector first.
    BitSetViolation,
    /// Simulated sudden power failure interrupted the flash operation.
    PowerCut,
}

impl fmt::Display for FlashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds => f.write_str("flash access out of bounds"),
            Self::Unaligned => f.write_str("flash access misaligned"),
            Self::BitSetViolation => {
                f.write_str("NOR flash cannot flip 0 bits back to 1 without erase")
            }
            Self::PowerCut => f.write_str("simulated power cut"),
        }
    }
}

impl core::error::Error for FlashError {}

impl NorFlashError for FlashError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::OutOfBounds => NorFlashErrorKind::OutOfBounds,
            Self::Unaligned => NorFlashErrorKind::NotAligned,
            Self::BitSetViolation | Self::PowerCut => NorFlashErrorKind::Other,
        }
    }
}

impl From<NorFlashErrorKind> for FlashError {
    fn from(kind: NorFlashErrorKind) -> Self {
        match kind {
            NorFlashErrorKind::NotAligned => Self::Unaligned,
            // The bounds and alignment checks return no other kind.
            _ => Self::OutOfBounds,
        }
    }
}

/// Strict NOR-flash simulator enforcing `1 -> 0` writes, `0xFF` erase state, and erase counters.
///
/// Reads and writes have to be aligned to 4 bytes, as with `esp-storage` on an ESP32.
#[derive(Debug, Clone)]
pub struct MemFlash<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> {
    bytes: [u8; TOTAL],
    erase_counts: [u32; SECTORS],
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize>
    MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    /// Creates an erased (`0xFF`) flash partition.
    ///
    /// # Panics
    /// Panics at runtime if `SECTORS * SECTOR_SIZE != TOTAL`.
    #[must_use]
    pub const fn new() -> Self {
        assert!(SECTORS * SECTOR_SIZE == TOTAL);
        Self {
            bytes: [0xFF; TOTAL],
            erase_counts: [0u32; SECTORS],
        }
    }

    /// Raw slice access for inspection during tests.
    #[must_use]
    pub fn raw(&self) -> &[u8] {
        &self.bytes
    }

    /// Per-sector erase counters for wear-leveling audits.
    #[must_use]
    pub const fn erase_counts(&self) -> &[u32; SECTORS] {
        &self.erase_counts
    }

    /// Minimum and maximum erase counts across all sectors.
    #[must_use]
    pub fn wear_spread(&self) -> (u32, u32) {
        let mut min = u32::MAX;
        let mut max = 0u32;
        let mut i = 0;
        while i < SECTORS {
            let c = self.erase_counts[i];
            if c < min {
                min = c;
            }
            if c > max {
                max = c;
            }
            i += 1;
        }
        (if SECTORS == 0 { 0 } else { min }, max)
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> Default
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> ErrorType
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    type Error = FlashError;
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> ReadNorFlash
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const READ_SIZE: usize = 4;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), FlashError> {
        check_read(self, offset, bytes.len())?;
        let at = offset as usize;
        bytes.copy_from_slice(&self.bytes[at..at + bytes.len()]);
        Ok(())
    }

    fn capacity(&self) -> usize {
        TOTAL
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> NorFlash
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), FlashError> {
        check_erase(self, from, to)?;
        let (from, to) = (from as usize, to as usize);
        self.bytes[from..to].fill(0xFF);
        for count in &mut self.erase_counts[from / SECTOR_SIZE..to / SECTOR_SIZE] {
            *count = count.saturating_add(1);
        }
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), FlashError> {
        check_write(self, offset, bytes.len())?;
        let at = offset as usize;
        for (slot, &b) in self.bytes[at..at + bytes.len()].iter_mut().zip(bytes) {
            // In real NOR flash, programming can only clear bits from 1 to 0.
            if (!*slot & b) != 0 {
                return Err(FlashError::BitSetViolation);
            }
            *slot &= b;
        }
        Ok(())
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> MultiwriteNorFlash
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
}

/// Wrapper around [`MemFlash`] that simulates a sudden power loss after programming
/// a specified byte budget (leaving partial writes on flash).
#[derive(Debug, Clone)]
pub struct FaultingFlash<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> {
    inner: MemFlash<SECTORS, SECTOR_SIZE, TOTAL>,
    bytes_until_cut: Option<usize>,
    erases_until_cut: Option<usize>,
    bytes_written: usize,
    erases_done: usize,
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize>
    FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    /// Wraps an existing flash state with no pending fault.
    #[must_use]
    pub const fn new(inner: MemFlash<SECTORS, SECTOR_SIZE, TOTAL>) -> Self {
        Self {
            inner,
            bytes_until_cut: None,
            erases_until_cut: None,
            bytes_written: 0,
            erases_done: 0,
        }
    }

    /// Arms a power cut after `byte_budget` bytes are programmed (partial write allowed).
    pub fn arm_write_cut(&mut self, byte_budget: usize) {
        self.bytes_until_cut = Some(byte_budget);
        self.bytes_written = 0;
    }

    /// Arms a power cut right before the Nth sector erase finishes.
    pub fn arm_erase_cut(&mut self, erase_index: usize) {
        self.erases_until_cut = Some(erase_index);
        self.erases_done = 0;
    }

    /// Unwraps the underlying flash state (preserving any torn bytes written before the cut).
    #[must_use]
    pub fn into_inner(self) -> MemFlash<SECTORS, SECTOR_SIZE, TOTAL> {
        self.inner
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> ErrorType
    for FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    type Error = FlashError;
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> ReadNorFlash
    for FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const READ_SIZE: usize = 4;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), FlashError> {
        self.inner.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        TOTAL
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> NorFlash
    for FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), FlashError> {
        if let Some(target) = self.erases_until_cut {
            if self.erases_done == target {
                check_erase(self, from, to)?;
                // Simulate a half-erased sector: 0xFF first, old data after it.
                let start = from as usize;
                self.inner.bytes[start..start + (SECTOR_SIZE / 2)].fill(0xFF);
                self.erases_done += 1;
                return Err(FlashError::PowerCut);
            }
            self.erases_done += 1;
        }
        self.inner.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), FlashError> {
        if let Some(budget) = self.bytes_until_cut {
            let remaining = budget.saturating_sub(self.bytes_written);
            if remaining < bytes.len() {
                check_write(self, offset, bytes.len())?;
                // Simulate torn write: write the prefix byte-by-byte (only 1->0) then drop power.
                let at = offset as usize;
                for (slot, &b) in self.inner.bytes[at..].iter_mut().zip(&bytes[..remaining]) {
                    *slot &= b;
                }
                self.bytes_written = budget;
                return Err(FlashError::PowerCut);
            }
            self.bytes_written += bytes.len();
        }
        self.inner.write(offset, bytes)
    }
}

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> MultiwriteNorFlash
    for FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
}
