//! Power-fail-safe, round-robin wear-leveled circular record log over NOR flash.
//!
//! Zero heap allocation (`no_std`, no `alloc` required). Every record writes its header
//! and payload first, and commits by writing [`COMMIT_MARKER`] last. On remount after a
//! sudden power cut, the torn bytes of the interrupted record are zeroed (NOR flash can
//! always clear bits) and readers skip zeroed words, so the log keeps writing in the same
//! sector and loses nothing but the record that was being written.

use core::fmt;

use embedded_storage::nor_flash::MultiwriteNorFlash;

use crate::format::{
    align_up, record_slot_len, RecordHeader, SectorHeader, ALIGN, COMMIT_LEN, COMMIT_MARKER,
    RECORD_HEADER_LEN, SECTOR_HEADER_LEN,
};

/// Maximum single-record payload handled by stack staging inside `append`.
pub const MAX_RECORD_PAYLOAD: usize = 256;

/// Errors returned by [`NorLog`] operations.
///
/// `E` is the error of the flash driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogError<E> {
    /// The flash driver returned an error.
    Flash(E),
    /// Record payload exceeded sector capacity or [`MAX_RECORD_PAYLOAD`].
    PayloadTooLarge,
    /// Caller buffer too small to hold the decoded record payload.
    BufferTooSmall,
    /// The log does not fit this flash. It needs at least 2 sectors with space for a sector
    /// header and a record, a start address and a sector size that the driver can erase, read
    /// and write sizes of 1, 2 or 4 bytes, and an end inside the flash.
    InvalidGeometry,
}

impl<E> From<E> for LogError<E> {
    fn from(value: E) -> Self {
        Self::Flash(value)
    }
}

impl<E: fmt::Debug> fmt::Display for LogError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flash(e) => write!(f, "flash error: {e:?}"),
            Self::PayloadTooLarge => f.write_str("record payload exceeds limit or sector capacity"),
            Self::BufferTooSmall => f.write_str("caller scratch buffer too small for record"),
            Self::InvalidGeometry => f.write_str("the log does not fit this flash"),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for LogError<E> {}

/// Live mount summary returned by [`NorLog::stats`].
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

/// A buffer on a 4-byte boundary. `esp-storage` copies any other buffer through 4 KiB of stack.
#[repr(align(4))]
struct Aligned<const N: usize>([u8; N]);

const ZEROS: Aligned<64> = Aligned([0u8; 64]);

/// The part of the flash that belongs to the log. Turns a sector and an offset into an address.
#[derive(Debug)]
struct Region<F, const SECTOR_SIZE: usize> {
    flash: F,
    start: u32,
}

impl<F: MultiwriteNorFlash, const SECTOR_SIZE: usize> Region<F, SECTOR_SIZE> {
    /// `mount` has checked that every address up to the end of the log fits a `u32`.
    #[allow(clippy::cast_possible_truncation)]
    const fn address(&self, sector: usize, offset: usize) -> u32 {
        self.start + (sector * SECTOR_SIZE + offset) as u32
    }

    fn read(&mut self, sector: usize, offset: usize, buf: &mut [u8]) -> Result<(), F::Error> {
        self.flash.read(self.address(sector, offset), buf)
    }

    /// Reads a buffer of any length with aligned reads only: many drivers refuse other ones.
    fn read_any(&mut self, sector: usize, offset: usize, buf: &mut [u8]) -> Result<(), F::Error> {
        let whole = buf.len() - buf.len() % ALIGN;
        let (words, rest) = buf.split_at_mut(whole);
        if !words.is_empty() {
            self.read(sector, offset, words)?;
        }
        if !rest.is_empty() {
            let mut last = Aligned([0u8; ALIGN]);
            self.read(sector, offset + whole, &mut last.0)?;
            rest.copy_from_slice(&last.0[..rest.len()]);
        }
        Ok(())
    }

    fn write(&mut self, sector: usize, offset: usize, bytes: &[u8]) -> Result<(), F::Error> {
        self.flash.write(self.address(sector, offset), bytes)
    }

    fn erase(&mut self, sector: usize) -> Result<(), F::Error> {
        let from = self.address(sector, 0);
        self.flash.erase(from, self.address(sector, SECTOR_SIZE))
    }
}

/// Zero-allocation circular NOR-flash record log.
///
/// Requires `SECTORS >= 2` so rotating off a full sector always leaves older valid sectors intact.
///
/// `SECTORS` and `SECTOR_SIZE` belong to the data on the flash. A later firmware may add sectors
/// at the end. With fewer sectors or another sector size, [`mount`](Self::mount) finds only a
/// part of the records, and can give out numbers a second time.
///
/// The flash has to allow a second write to the same word ([`MultiwriteNorFlash`]), because
/// recovery zeroes the bytes that a power cut left half-written.
#[derive(Debug)]
pub struct NorLog<F, const SECTORS: usize, const SECTOR_SIZE: usize> {
    region: Region<F, SECTOR_SIZE>,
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

impl<F: MultiwriteNorFlash, const SECTORS: usize, const SECTOR_SIZE: usize>
    NorLog<F, SECTORS, SECTOR_SIZE>
{
    /// Mounts the log at address `start` of `flash`, or starts a new one if there is none.
    ///
    /// The log owns `SECTORS * SECTOR_SIZE` bytes from `start` on, and **erases what it finds
    /// there** if that is not a log. Take the address from your partition table: at address 0,
    /// most chips keep the bootloader. Inside a partition driver, `start` is 0.
    ///
    /// Pass `&mut flash` to keep the driver when mounting fails.
    ///
    /// Scans all sector headers, validates CRCs, walks committed records in ascending generation
    /// order, and positions the write cursor after the last valid record. A torn record at the
    /// end of the active sector is zeroed and the cursor moves past it; only damage followed by
    /// more written data (not a torn tail) makes the log roll to the next sector instead.
    ///
    /// # Errors
    /// Returns [`LogError::InvalidGeometry`], having changed nothing, if the log does not fit
    /// the flash, or [`LogError::Flash`] if the driver fails.
    pub fn mount(flash: F, start: u32) -> Result<Self, LogError<F::Error>> {
        if !Self::fits(&flash, start) {
            return Err(LogError::InvalidGeometry);
        }
        let mut region = Region::<F, SECTOR_SIZE> { flash, start };
        let mut generations = [0u32; SECTORS];
        let mut best_sector: Option<usize> = None;
        let mut best_gen: u32 = 0;

        for (sector, gen_slot) in generations.iter_mut().enumerate() {
            let mut hbuf = Aligned([0u8; SECTOR_HEADER_LEN]);
            region.read(sector, 0, &mut hbuf.0)?;
            let sec_u16 = u16::try_from(sector).map_err(|_| LogError::InvalidGeometry)?;
            if let Some(hdr) = SectorHeader::decode(&hbuf.0, sec_u16) {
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
            region.erase(0)?;
            let hdr = SectorHeader {
                generation: 1,
                sector_idx: 0,
            };
            region.write(0, 0, &Aligned(hdr.encode()).0)?;
            generations[0] = 1;
            return Ok(Self {
                region,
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
        let mut scratch = Aligned([0u8; MAX_RECORD_PAYLOAD]);

        // Count live records across every valid sector and find active cursor.
        for (sector, &generation) in generations.iter().enumerate() {
            if generation == 0 {
                continue;
            }
            let (count, last_seq, cursor, dirty) =
                scan_sector(&mut region, sector, &mut scratch.0)?;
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
            region,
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

    /// Whether the log fits `flash` at `start`, and the driver can do what the log needs.
    fn fits(flash: &F, start: u32) -> bool {
        let end = SECTORS
            .checked_mul(SECTOR_SIZE)
            .and_then(|len| len.checked_add(start as usize));
        SECTORS >= 2
            && u16::try_from(SECTORS).is_ok()
            && SECTOR_SIZE > SECTOR_HEADER_LEN + RECORD_HEADER_LEN + COMMIT_LEN
            && SECTOR_SIZE.is_multiple_of(ALIGN)
            && SECTOR_SIZE.is_multiple_of(F::ERASE_SIZE)
            && (start as usize).is_multiple_of(F::ERASE_SIZE)
            && ALIGN.is_multiple_of(F::READ_SIZE)
            && ALIGN.is_multiple_of(F::WRITE_SIZE)
            && end.is_some_and(|end| end <= flash.capacity() && u32::try_from(end).is_ok())
    }

    /// Consumes the log and returns the underlying flash device.
    #[must_use]
    pub fn release(self) -> F {
        self.region.flash
    }

    /// Returns a read-only reference to the underlying flash device.
    #[must_use]
    pub const fn flash(&self) -> &F {
        &self.region.flash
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
    /// half-written bytes skippable, so later records stay readable. The failed record is not in
    /// the log then. Only if the power goes before that next `append`, and all of the record had
    /// reached the flash, the next mount finds it and keeps it.
    ///
    /// # Errors
    /// Returns [`LogError::PayloadTooLarge`] or [`LogError::Flash`] (e.g. simulated power cut).
    pub fn append(&mut self, payload: &[u8]) -> Result<u64, LogError<F::Error>> {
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
        if let Err(err) = self.write_record(&header, payload) {
            self.torn = true;
            return Err(err.into());
        }

        self.write_cursor += slot;
        self.next_seq += 1;
        self.live_records += 1;
        Ok(seq)
    }

    /// Writes header, padded payload and, last, the commit marker of one record at the cursor.
    fn write_record(&mut self, header: &RecordHeader, payload: &[u8]) -> Result<(), F::Error> {
        let (sector, at) = (self.active_sector, self.write_cursor);
        self.region.write(sector, at, &Aligned(header.encode()).0)?;

        // Pad the payload to the 4-byte write alignment with 0xFF.
        let aligned = align_up(payload.len());
        if aligned > 0 {
            let mut padded = Aligned([0xFFu8; MAX_RECORD_PAYLOAD]);
            padded.0[..payload.len()].copy_from_slice(payload);
            self.region
                .write(sector, at + RECORD_HEADER_LEN, &padded.0[..aligned])?;
        }

        // Commit marker last: a record cut short before this never reads as committed.
        let marker = Aligned(COMMIT_MARKER);
        self.region
            .write(sector, at + RECORD_HEADER_LEN + aligned, &marker.0)
    }

    /// Replays all committed records from oldest sector generation to newest, invoking `visitor`.
    ///
    /// # Errors
    /// Returns [`LogError`] if reading flash fails or `scratch` is smaller than a stored record.
    pub fn iter_records<V>(
        &mut self,
        scratch: &mut [u8],
        mut visitor: V,
    ) -> Result<usize, LogError<F::Error>>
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

            // Behind the write cursor there may be a record whose append failed: not in the log.
            let end = if sec == self.active_sector {
                self.write_cursor
            } else {
                SECTOR_SIZE
            };
            let mut offset = SECTOR_HEADER_LEN;
            while offset < end {
                match read_slot(&mut self.region, sec, offset, scratch)? {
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
    pub fn latest(&mut self, buf: &mut [u8]) -> Result<Option<(u64, usize)>, LogError<F::Error>> {
        let mut found: Option<(u64, usize)> = None;
        let mut tmp = Aligned([0u8; MAX_RECORD_PAYLOAD]);
        let mut winner = [0u8; MAX_RECORD_PAYLOAD];
        self.iter_records(&mut tmp.0, |seq, payload| {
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

    /// Whether a reader finds any record in `sector`.
    fn has_record(&mut self, sector: usize) -> Result<bool, LogError<F::Error>> {
        let mut scratch = Aligned([0u8; MAX_RECORD_PAYLOAD]);
        let mut offset = SECTOR_HEADER_LEN;
        loop {
            match read_slot(&mut self.region, sector, offset, &mut scratch.0)? {
                Slot::Record { .. } => return Ok(true),
                Slot::Dead => offset += ALIGN,
                Slot::End | Slot::Dirty => return Ok(false),
            }
        }
    }

    /// Makes torn bytes at the write cursor skippable, or rolls to the next sector if they
    /// are not a torn tail.
    fn recover_tail(&mut self) -> Result<(), LogError<F::Error>> {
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
    fn bury_tail(&mut self, offset: usize) -> Result<bool, LogError<F::Error>> {
        let sector = self.active_sector;
        let limit = (offset + record_slot_len(MAX_RECORD_PAYLOAD)).min(SECTOR_SIZE);

        let mut chunk = Aligned([0u8; 64]);
        let mut at = limit;
        while at < SECTOR_SIZE {
            let n = (SECTOR_SIZE - at).min(chunk.0.len());
            self.region.read(sector, at, &mut chunk.0[..n])?;
            if chunk.0[..n].iter().any(|&b| b != 0xFF) {
                return Ok(false);
            }
            at += n;
        }

        let mut end = offset;
        at = offset;
        while at < limit {
            let n = (limit - at).min(chunk.0.len());
            self.region.read(sector, at, &mut chunk.0[..n])?;
            if let Some(last) = chunk.0[..n].iter().rposition(|&b| b != 0xFF) {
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
            let n = (end - at).min(ZEROS.0.len());
            self.region.write(sector, at, &ZEROS.0[..n])?;
            at += n;
        }
        self.region.write(sector, offset, &ZEROS.0[..ALIGN])?;
        self.write_cursor = end;
        Ok(true)
    }

    /// Strict round-robin sector rotation: erases `(active + 1) % SECTORS` (always the oldest
    /// sector), stamps `active_generation + 1`, and updates `live_records`.
    ///
    /// An active sector without a single record, only torn ones, is erased and used again
    /// instead. Otherwise a row of power cuts, as an empty battery makes them, would erase one
    /// sector of good records after the other, and in the end the record numbers with them.
    fn rotate_sector(&mut self) -> Result<(), LogError<F::Error>> {
        let next_sec = if self.has_record(self.active_sector)? {
            (self.active_sector + 1) % SECTORS
        } else {
            // Until the erase is done, not even a small record may go into what is left of it.
            self.write_cursor = SECTOR_SIZE;
            self.active_sector
        };
        if self.generations[next_sec] > 0 {
            let mut scratch = Aligned([0u8; MAX_RECORD_PAYLOAD]);
            let (dropped, _, _, _) = scan_sector(&mut self.region, next_sec, &mut scratch.0)?;
            // Its records are out of the log from here on, also if the erase fails half-way.
            self.generations[next_sec] = 0;
            self.live_records = self.live_records.saturating_sub(dropped);
            // Without a header first: a sector that a power cut leaves half-erased must not look
            // like a part of the log, least of all like the active one.
            self.region
                .write(next_sec, 0, &ZEROS.0[..SECTOR_HEADER_LEN])?;
        }

        self.region.erase(next_sec)?;
        let next_gen = self.active_generation.wrapping_add(1).max(1);
        let sec_u16 = u16::try_from(next_sec).map_err(|_| LogError::InvalidGeometry)?;
        let hdr = SectorHeader {
            generation: next_gen,
            sector_idx: sec_u16,
        };
        self.region.write(next_sec, 0, &Aligned(hdr.encode()).0)?;

        self.generations[next_sec] = next_gen;
        self.active_sector = next_sec;
        self.active_generation = next_gen;
        self.write_cursor = SECTOR_HEADER_LEN;
        Ok(())
    }
}

/// Scans one sector, returning `(valid_count, max_seq, clean_cursor, tail_dirty)`.
fn scan_sector<F: MultiwriteNorFlash, const SECTOR_SIZE: usize>(
    region: &mut Region<F, SECTOR_SIZE>,
    sector: usize,
    scratch: &mut [u8; MAX_RECORD_PAYLOAD],
) -> Result<(usize, u64, usize, bool), LogError<F::Error>> {
    let mut offset = SECTOR_HEADER_LEN;
    let mut count = 0usize;
    let mut max_seq = 0u64;

    loop {
        match read_slot(region, sector, offset, scratch)? {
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
fn read_slot<F: MultiwriteNorFlash, const SECTOR_SIZE: usize>(
    region: &mut Region<F, SECTOR_SIZE>,
    sector: usize,
    offset: usize,
    scratch: &mut [u8],
) -> Result<Slot, LogError<F::Error>> {
    if offset + ALIGN > SECTOR_SIZE {
        return Ok(Slot::End);
    }
    let mut word = Aligned([0u8; ALIGN]);
    region.read(sector, offset, &mut word.0)?;
    // A record header starts with its tag, never with a zero word.
    if word.0 == [0u8; ALIGN] {
        return Ok(Slot::Dead);
    }
    if offset + RECORD_HEADER_LEN > SECTOR_SIZE {
        return Ok(if word.0 == [0xFF; ALIGN] {
            Slot::End
        } else {
            Slot::Dirty
        });
    }
    let mut hbuf = Aligned([0u8; RECORD_HEADER_LEN]);
    region.read(sector, offset, &mut hbuf.0)?;
    if RecordHeader::is_erased(&hbuf.0) {
        return Ok(Slot::End);
    }
    let Some(hdr) = RecordHeader::decode(&hbuf.0) else {
        return Ok(Slot::Dirty);
    };
    let len = usize::from(hdr.len);
    let slot = record_slot_len(len);
    if len > MAX_RECORD_PAYLOAD || offset + slot > SECTOR_SIZE {
        return Ok(Slot::Dirty);
    }
    let mut commit = Aligned([0u8; COMMIT_LEN]);
    let commit_at = offset + RECORD_HEADER_LEN + align_up(len);
    region.read(sector, commit_at, &mut commit.0)?;
    if commit.0 != COMMIT_MARKER {
        return Ok(Slot::Dirty);
    }
    let payload = scratch.get_mut(..len).ok_or(LogError::BufferTooSmall)?;
    region.read_any(sector, offset + RECORD_HEADER_LEN, payload)?;
    if !hdr.matches(payload) {
        return Ok(Slot::Dirty);
    }
    Ok(Slot::Record {
        seq: hdr.seq,
        len,
        slot,
    })
}
