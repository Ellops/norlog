//! NOR-flash hardware abstraction plus realistic in-memory and power-faulting test backends.

use core::fmt;

/// Errors returned by a [`NorFlash`] backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    /// Offset or slice length exceeded flash bounds.
    OutOfBounds,
    /// Write or erase offset/length violated [`NorFlash::WRITE_ALIGN`].
    Unaligned,
    /// Attempted a `0 -> 1` bit transition without erasing the sector first.
    BitSetViolation,
    /// Sector index exceeded the partition's sector count.
    InvalidSector,
    /// Simulated sudden power failure interrupted the flash operation.
    PowerCut,
}

impl fmt::Display for FlashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds => f.write_str("flash access out of bounds"),
            Self::Unaligned => f.write_str("flash write/erase misaligned"),
            Self::BitSetViolation => {
                f.write_str("NOR flash cannot flip 0 bits back to 1 without erase")
            }
            Self::InvalidSector => f.write_str("invalid flash sector index"),
            Self::PowerCut => f.write_str("simulated power cut"),
        }
    }
}

impl core::error::Error for FlashError {}

/// Minimal `#![no_std]` abstraction over a uniform-sector NOR-flash partition.
pub trait NorFlash {
    /// Minimum programmable write alignment in bytes (e.g. `4` on ESP32-C3 / STM32F4).
    const WRITE_ALIGN: usize;

    /// Reads `buf.len()` bytes starting at absolute byte `offset`.
    ///
    /// # Errors
    /// Returns [`FlashError::OutOfBounds`] if the slice exceeds the partition.
    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), FlashError>;

    /// Programs `data` at absolute byte `offset`, only clearing `1 -> 0` bits.
    ///
    /// # Errors
    /// Returns [`FlashError`] on bounds, alignment, or `0 -> 1` NOR physics violations.
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError>;

    /// Erases an entire sector back to `0xFF`.
    ///
    /// # Errors
    /// Returns [`FlashError::InvalidSector`] when `sector` is out of range.
    fn erase_sector(&mut self, sector: usize) -> Result<(), FlashError>;
}

/// Strict NOR-flash simulator enforcing `1 -> 0` writes, `0xFF` erase state, and erase counters.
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

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> NorFlash
    for MemFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const WRITE_ALIGN: usize = 4;

    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), FlashError> {
        let end = offset
            .checked_add(buf.len())
            .ok_or(FlashError::OutOfBounds)?;
        if end > TOTAL {
            return Err(FlashError::OutOfBounds);
        }
        buf.copy_from_slice(&self.bytes[offset..end]);
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        if !offset.is_multiple_of(Self::WRITE_ALIGN)
            || !data.len().is_multiple_of(Self::WRITE_ALIGN)
        {
            return Err(FlashError::Unaligned);
        }
        let end = offset
            .checked_add(data.len())
            .ok_or(FlashError::OutOfBounds)?;
        if end > TOTAL {
            return Err(FlashError::OutOfBounds);
        }
        for (slot, &b) in self.bytes[offset..end].iter_mut().zip(data.iter()) {
            // In real NOR flash, programming can only clear bits from 1 to 0.
            if (!*slot & b) != 0 {
                return Err(FlashError::BitSetViolation);
            }
            *slot &= b;
        }
        Ok(())
    }

    fn erase_sector(&mut self, sector: usize) -> Result<(), FlashError> {
        if sector >= SECTORS {
            return Err(FlashError::InvalidSector);
        }
        let start = sector * SECTOR_SIZE;
        self.bytes[start..start + SECTOR_SIZE].fill(0xFF);
        self.erase_counts[sector] = self.erase_counts[sector].saturating_add(1);
        Ok(())
    }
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

impl<const SECTORS: usize, const SECTOR_SIZE: usize, const TOTAL: usize> NorFlash
    for FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>
{
    const WRITE_ALIGN: usize = 4;

    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), FlashError> {
        self.inner.read(offset, buf)
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        if let Some(budget) = self.bytes_until_cut {
            let remaining = budget.saturating_sub(self.bytes_written);
            if remaining < data.len() {
                // Simulate torn write: write the prefix byte-by-byte (only 1->0) then drop power.
                let end = offset
                    .checked_add(remaining)
                    .ok_or(FlashError::OutOfBounds)?;
                if end > TOTAL {
                    return Err(FlashError::OutOfBounds);
                }
                for (slot, &b) in self.inner.bytes[offset..end]
                    .iter_mut()
                    .zip(data[..remaining].iter())
                {
                    *slot &= b;
                }
                self.bytes_written = budget;
                return Err(FlashError::PowerCut);
            }
            self.bytes_written += data.len();
        }
        self.inner.write(offset, data)
    }

    fn erase_sector(&mut self, sector: usize) -> Result<(), FlashError> {
        if let Some(target) = self.erases_until_cut {
            if self.erases_done == target {
                // Simulate half-erased sector corrupted with partial 0xFF / old data.
                let start = sector * SECTOR_SIZE;
                self.inner.bytes[start..start + (SECTOR_SIZE / 2)].fill(0xFF);
                self.erases_done += 1;
                return Err(FlashError::PowerCut);
            }
            self.erases_done += 1;
        }
        self.inner.erase_sector(sector)
    }
}
