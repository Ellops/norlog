//! Power-fail-safe, round-robin wear-leveled circular record log over NOR flash.
//!
//! Zero heap allocation (`no_std`, no `alloc` required). Every record writes its header
//! and payload first, and commits by writing [`COMMIT_MARKER`] last. On remount after a
//! sudden power cut, the torn bytes of the interrupted record are zeroed (NOR flash can
//! always clear bits) and readers skip zeroed words, so the log keeps writing in the same
//! sector and loses nothing but the record that was being written.

use core::fmt;

use crate::flash::{FlashError, NorFlash};
use crate::format::{
    align_up, record_slot_len, RecordHeader, SectorHeader, ALIGN, COMMIT_LEN, COMMIT_MARKER,
    RECORD_HEADER_LEN, SECTOR_HEADER_LEN,
};

/// Maximum single-record payload handled by stack staging inside `append`.
pub const MAX_RECORD_PAYLOAD: usize = 256;

/// Errors returned by [`FlashLog`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogError {
    /// Underlying flash error (bounds, alignment, bit-set violation, or power cut).
    Flash(FlashError),
    /// Record payload exceeded sector capacity or [`MAX_RECORD_PAYLOAD`].
    PayloadTooLarge,
    /// Caller buffer too small to hold the decoded record payload.
    BufferTooSmall,
    /// Flash geometry requires at least 2 sectors, a sector size that is a multiple of 4 and
    /// space for a sector header + 1 record.
    InvalidGeometry,
}

impl From<FlashError> for LogError {
    fn from(value: FlashError) -> Self {
        Self::Flash(value)
    }
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flash(e) => write!(f, "flash error: {e}"),
            Self::PayloadTooLarge => f.write_str("record payload exceeds limit or sector capacity"),
            Self::BufferTooSmall => f.write_str("caller scratch buffer too small for record"),
            Self::InvalidGeometry => f.write_str("flash geometry must have >= 2 usable sectors"),
        }
    }
}

impl core::error::Error for LogError {}

/// Live mount summary returned by [`FlashLog::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogStats {
    /// Current active sector index.
    pub active_sector: usize,
    /// Current sector generation number.
    pub generation: u32,
    /// Next sequence number to assign.
    pub next_seq: u64,
    /// Valid committed record count currently retained on flash.
    pub live_records: usize,
    /// Current write cursor offset inside the active sector.
    pub write_cursor: usize,
}

/// Zero-allocation circular NOR-flash record log.
///
/// Requires `SECTORS >= 2` so rotating off a full sector always leaves older valid sectors intact.
#[derive(Debug)]
pub struct FlashLog<F, const SECTORS: usize, const SECTOR_SIZE: usize> {
    flash: F,
    /// Ordered ring of generation counters indexed by sector number (`0` = empty/unformatted).
    generations: [u32; SECTORS],
    active_sector: usize,
    active_generation: u32,
    write_cursor: usize,
    next_seq: u64,
    live_records: usize,
    /// An append failed part-way, so bytes at the write cursor may be half-written.
    torn: bool,
}

impl<F: NorFlash, const SECTORS: usize, const SECTOR_SIZE: usize>
    FlashLog<F, SECTORS, SECTOR_SIZE>
{
    /// Mounts an existing log or formats sector 0 on blank/corrupted flash.
    ///
    /// Scans all sector headers, validates CRCs, walks committed records in ascending generation
    /// order, and positions the write cursor after the last valid record. A torn record at the
    /// end of the active sector is zeroed and the cursor moves past it; only damage followed by
    /// more written data (not a torn tail) makes the log roll to the next sector instead.
    ///
    /// # Errors
    /// Returns [`LogError`] on invalid geometry or unrecoverable flash errors.
    pub fn mount(mut flash: F) -> Result<Self, LogError> {
        if SECTORS < 2
            || SECTOR_SIZE <= SECTOR_HEADER_LEN + RECORD_HEADER_LEN + COMMIT_LEN
            || !SECTOR_SIZE.is_multiple_of(ALIGN)
        {
            return Err(LogError::InvalidGeometry);
        }
        let mut generations = [0u32; SECTORS];
        let mut best_sector: Option<usize> = None;
        let mut best_gen: u32 = 0;

        for (sector, gen_slot) in generations.iter_mut().enumerate() {
            let mut hbuf = [0u8; SECTOR_HEADER_LEN];
            flash.read(sector * SECTOR_SIZE, &mut hbuf)?;
            let sec_u16 = u16::try_from(sector).map_err(|_| LogError::InvalidGeometry)?;
            if let Some(hdr) = SectorHeader::decode(&hbuf, sec_u16) {
                if hdr.generation > 0 {
                    *gen_slot = hdr.generation;
                    if best_sector.is_none() || hdr.generation > best_gen {
                        best_gen = hdr.generation;
                        best_sector = Some(sector);
                    }
                }
            }
        }

        let Some(active_sector) = best_sector else {
            // Blank or fully wiped flash: format sector 0 at generation 1.
            flash.erase_sector(0)?;
            let hdr = SectorHeader {
                generation: 1,
                sector_idx: 0,
            };
            flash.write(0, &hdr.encode())?;
            generations[0] = 1;
            return Ok(Self {
                flash,
                generations,
                active_sector: 0,
                active_generation: 1,
                write_cursor: SECTOR_HEADER_LEN,
                next_seq: 1,
                live_records: 0,
                torn: false,
            });
        };

        let mut max_seq = 0u64;
        let mut live_records = 0usize;
        let mut active_cursor = SECTOR_HEADER_LEN;
        let mut active_tail_dirty = false;
        let mut scratch = [0u8; MAX_RECORD_PAYLOAD];

        // Count live records across every valid sector and find active cursor.
        for (sector, &generation) in generations.iter().enumerate() {
            if generation == 0 {
                continue;
            }
            let (count, last_seq, cursor, dirty) =
                scan_sector::<F, SECTOR_SIZE>(&mut flash, sector, &mut scratch)?;
            live_records += count;
            if last_seq > max_seq {
                max_seq = last_seq;
            }
            if sector == active_sector {
                active_cursor = cursor;
                active_tail_dirty = dirty;
            }
        }

        let mut log = Self {
            flash,
            generations,
            active_sector,
            active_generation: best_gen,
            write_cursor: active_cursor,
            next_seq: max_seq + 1,
            live_records,
            torn: false,
        };

        // A power cut left part of a record at the end of the active sector: make it skippable
        // and write after it, instead of erasing the oldest sector to get clean space.
        if active_tail_dirty {
            log.recover_tail()?;
        }

        Ok(log)
    }

    /// Consumes the log and returns the underlying flash device.
    #[must_use]
    pub fn release(self) -> F {
        self.flash
    }

    /// Returns a read-only reference to the underlying flash device.
    #[must_use]
    pub const fn flash(&self) -> &F {
        &self.flash
    }

    /// Returns a snapshot of current mount state and write cursor.
    #[must_use]
    pub const fn stats(&self) -> LogStats {
        LogStats {
            active_sector: self.active_sector,
            generation: self.active_generation,
            next_seq: self.next_seq,
            live_records: self.live_records,
            write_cursor: self.write_cursor,
        }
    }

    /// Appends one payload slice durably and returns its assigned 1-based sequence number.
    ///
    /// If a write fails part-way, the error is returned and the next `append` first makes the
    /// half-written bytes skippable, so later records stay readable.
    ///
    /// # Errors
    /// Returns [`LogError::PayloadTooLarge`] or [`LogError::Flash`] (e.g. simulated power cut).
    pub fn append(&mut self, payload: &[u8]) -> Result<u64, LogError> {
        if payload.len() > MAX_RECORD_PAYLOAD {
            return Err(LogError::PayloadTooLarge);
        }
        let slot = record_slot_len(payload.len());
        if SECTOR_HEADER_LEN + slot > SECTOR_SIZE {
            return Err(LogError::PayloadTooLarge);
        }
        if self.torn {
            self.recover_tail()?;
            self.torn = false;
        }
        if self.write_cursor + slot > SECTOR_SIZE {
            self.rotate_sector()?;
        }

        let seq = self.next_seq;
        let header = RecordHeader::new(seq, payload).ok_or(LogError::PayloadTooLarge)?;
        let base = self.active_sector * SECTOR_SIZE + self.write_cursor;
        if let Err(err) = self.write_record(base, &header, payload) {
            self.torn = true;
            return Err(err);
        }

        self.write_cursor += slot;
        self.next_seq += 1;
        self.live_records += 1;
        Ok(seq)
    }

    /// Writes header, padded payload and, last, the commit marker of one record at `base`.
    fn write_record(
        &mut self,
        base: usize,
        header: &RecordHeader,
        payload: &[u8],
    ) -> Result<(), LogError> {
        self.flash.write(base, &header.encode())?;

        // Pad the payload to the 4-byte write alignment with 0xFF.
        let aligned = align_up(payload.len());
        if aligned > 0 {
            let mut padded = [0xFFu8; MAX_RECORD_PAYLOAD];
            padded[..payload.len()].copy_from_slice(payload);
            self.flash
                .write(base + RECORD_HEADER_LEN, &padded[..aligned])?;
        }

        // Commit marker last: a record cut short before this never reads as committed.
        self.flash
            .write(base + RECORD_HEADER_LEN + aligned, &COMMIT_MARKER)?;
        Ok(())
    }

    /// Replays all committed records from oldest sector generation to newest, invoking `visitor`.
    ///
    /// # Errors
    /// Returns [`LogError`] if reading flash fails or `scratch` is smaller than a stored record.
    pub fn iter_records<V>(&mut self, scratch: &mut [u8], mut visitor: V) -> Result<usize, LogError>
    where
        V: FnMut(u64, &[u8]),
    {
        // Order valid sectors strictly by ascending generation without heap allocation.
        let mut visited_gen = 0u32;
        let mut total = 0usize;

        loop {
            let mut next_sector: Option<usize> = None;
            let mut next_gen = u32::MAX;
            for (sec, &g) in self.generations.iter().enumerate() {
                if g > visited_gen && g < next_gen {
                    next_gen = g;
                    next_sector = Some(sec);
                }
            }
            let Some(sec) = next_sector else {
                break;
            };
            visited_gen = next_gen;

            let mut offset = SECTOR_HEADER_LEN;
            loop {
                match read_slot::<F, SECTOR_SIZE>(&mut self.flash, sec, offset, scratch)? {
                    Slot::End | Slot::Dirty => break,
                    Slot::Dead => offset += ALIGN,
                    Slot::Record { seq, len, slot } => {
                        visitor(seq, &scratch[..len]);
                        total += 1;
                        offset += slot;
                    }
                }
            }
        }
        Ok(total)
    }

    /// Reads the newest committed record into `buf`, returning `Ok(Some((seq, payload_len)))`.
    ///
    /// # Errors
    /// Returns [`LogError`] on flash errors or undersized caller buffer.
    pub fn latest(&mut self, buf: &mut [u8]) -> Result<Option<(u64, usize)>, LogError> {
        let mut found: Option<(u64, usize)> = None;
        let mut tmp = [0u8; MAX_RECORD_PAYLOAD];
        let mut winner = [0u8; MAX_RECORD_PAYLOAD];
        self.iter_records(&mut tmp, |seq, payload| {
            let take = payload.len();
            winner[..take].copy_from_slice(payload);
            found = Some((seq, take));
        })?;
        if let Some((seq, len)) = found {
            if len > buf.len() {
                return Err(LogError::BufferTooSmall);
            }
            buf[..len].copy_from_slice(&winner[..len]);
            Ok(Some((seq, len)))
        } else {
            Ok(None)
        }
    }

    /// Makes torn bytes at the write cursor skippable, or rolls to the next sector if they
    /// are not a torn tail.
    fn recover_tail(&mut self) -> Result<(), LogError> {
        if !self.bury_tail(self.write_cursor)? {
            self.rotate_sector()?;
        }
        Ok(())
    }

    /// Zeroes the torn bytes that start at `offset` in the active sector and moves the write
    /// cursor past them. The word at `offset` is zeroed last: until then readers stop there, so
    /// a power cut during this step leaves the log as it was.
    ///
    /// Returns `false`, changing nothing, if written bytes reach further than one record slot
    /// past `offset`: that is damage in the middle of the sector, not a torn tail.
    fn bury_tail(&mut self, offset: usize) -> Result<bool, LogError> {
        const ZEROS: [u8; 64] = [0u8; 64];
        let base = self.active_sector * SECTOR_SIZE;
        let limit = (offset + record_slot_len(MAX_RECORD_PAYLOAD)).min(SECTOR_SIZE);

        let mut chunk = [0u8; 64];
        let mut at = limit;
        while at < SECTOR_SIZE {
            let n = (SECTOR_SIZE - at).min(chunk.len());
            self.flash.read(base + at, &mut chunk[..n])?;
            if chunk[..n].iter().any(|&b| b != 0xFF) {
                return Ok(false);
            }
            at += n;
        }

        let mut end = offset;
        at = offset;
        while at < limit {
            let n = (limit - at).min(chunk.len());
            self.flash.read(base + at, &mut chunk[..n])?;
            if let Some(last) = chunk[..n].iter().rposition(|&b| b != 0xFF) {
                end = at + last + 1;
            }
            at += n;
        }
        let end = align_up(end);
        if end == offset {
            return Ok(true);
        }

        at = offset + ALIGN;
        while at < end {
            let n = (end - at).min(ZEROS.len());
            self.flash.write(base + at, &ZEROS[..n])?;
            at += n;
        }
        self.flash.write(base + offset, &ZEROS[..ALIGN])?;
        self.write_cursor = end;
        Ok(true)
    }

    /// Strict round-robin sector rotation: erases `(active + 1) % SECTORS` (always the oldest
    /// sector), stamps `active_generation + 1`, and updates `live_records`.
    fn rotate_sector(&mut self) -> Result<(), LogError> {
        let next_sec = (self.active_sector + 1) % SECTORS;
        let mut dropped = 0usize;
        if self.generations[next_sec] > 0 {
            let mut scratch = [0u8; MAX_RECORD_PAYLOAD];
            let (count, _, _, _) =
                scan_sector::<F, SECTOR_SIZE>(&mut self.flash, next_sec, &mut scratch)?;
            dropped = count;
        }

        self.flash.erase_sector(next_sec)?;
        let next_gen = self.active_generation.wrapping_add(1).max(1);
        let sec_u16 = u16::try_from(next_sec).map_err(|_| LogError::InvalidGeometry)?;
        let hdr = SectorHeader {
            generation: next_gen,
            sector_idx: sec_u16,
        };
        self.flash.write(next_sec * SECTOR_SIZE, &hdr.encode())?;

        self.generations[next_sec] = next_gen;
        self.active_sector = next_sec;
        self.active_generation = next_gen;
        self.write_cursor = SECTOR_HEADER_LEN;
        self.live_records = self.live_records.saturating_sub(dropped);
        Ok(())
    }
}

/// Scans one sector, returning `(valid_count, max_seq, clean_cursor, tail_dirty)`.
fn scan_sector<F: NorFlash, const SECTOR_SIZE: usize>(
    flash: &mut F,
    sector: usize,
    scratch: &mut [u8; MAX_RECORD_PAYLOAD],
) -> Result<(usize, u64, usize, bool), LogError> {
    let mut offset = SECTOR_HEADER_LEN;
    let mut count = 0usize;
    let mut max_seq = 0u64;

    loop {
        match read_slot::<F, SECTOR_SIZE>(flash, sector, offset, scratch)? {
            Slot::End => return Ok((count, max_seq, offset, false)),
            Slot::Dirty => return Ok((count, max_seq, offset, true)),
            Slot::Dead => offset += ALIGN,
            Slot::Record { seq, slot, .. } => {
                count += 1;
                max_seq = max_seq.max(seq);
                offset += slot;
            }
        }
    }
}

/// What a reader finds at one offset of a sector.
enum Slot {
    /// Erased flash: nothing is written from here on.
    End,
    /// A zeroed word left by tail recovery: skip [`ALIGN`] bytes.
    Dead,
    /// A committed record whose `len`-byte payload is now in the scratch buffer.
    Record { seq: u64, len: usize, slot: usize },
    /// Torn or damaged bytes: readers stop here.
    Dirty,
}

/// Reads the slot at `offset` of `sector`, the one record parser both readers share.
fn read_slot<F: NorFlash, const SECTOR_SIZE: usize>(
    flash: &mut F,
    sector: usize,
    offset: usize,
    scratch: &mut [u8],
) -> Result<Slot, LogError> {
    let base = sector * SECTOR_SIZE;
    if offset + ALIGN > SECTOR_SIZE {
        return Ok(Slot::End);
    }
    let mut word = [0u8; ALIGN];
    flash.read(base + offset, &mut word)?;
    // A record header starts with its tag, never with a zero word.
    if word == [0u8; ALIGN] {
        return Ok(Slot::Dead);
    }
    if offset + RECORD_HEADER_LEN > SECTOR_SIZE {
        return Ok(if word == [0xFF; ALIGN] {
            Slot::End
        } else {
            Slot::Dirty
        });
    }
    let mut hbuf = [0u8; RECORD_HEADER_LEN];
    flash.read(base + offset, &mut hbuf)?;
    if RecordHeader::is_erased(&hbuf) {
        return Ok(Slot::End);
    }
    let Some(hdr) = RecordHeader::decode(&hbuf) else {
        return Ok(Slot::Dirty);
    };
    let len = usize::from(hdr.len);
    let slot = record_slot_len(len);
    if len > MAX_RECORD_PAYLOAD || offset + slot > SECTOR_SIZE {
        return Ok(Slot::Dirty);
    }
    let mut commit = [0u8; COMMIT_LEN];
    flash.read(
        base + offset + RECORD_HEADER_LEN + align_up(len),
        &mut commit,
    )?;
    if commit != COMMIT_MARKER {
        return Ok(Slot::Dirty);
    }
    let payload = scratch.get_mut(..len).ok_or(LogError::BufferTooSmall)?;
    if len > 0 {
        flash.read(base + offset + RECORD_HEADER_LEN, payload)?;
    }
    if !hdr.matches(payload) {
        return Ok(Slot::Dirty);
    }
    Ok(Slot::Record {
        seq: hdr.seq,
        len,
        slot,
    })
}
