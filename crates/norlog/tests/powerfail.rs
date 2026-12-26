use std::collections::{BTreeMap, VecDeque};

use norlog::embedded_storage::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashErrorKind, ReadNorFlash,
};
use norlog::format::{record_slot_len, SECTOR_HEADER_LEN};
use norlog::{FaultingFlash, LogError, MemFlash, NorLog};
use proptest::prelude::*;

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 256;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

/// Plain RAM flash without the `1 -> 0` check (like real parts), so tests can mount damaged
/// bytes. Write number `fail_at` (1-based; 0 = never) stops half-way and returns an error.
///
/// The read, write and erase sizes are free, to act as different chips.
struct RawFlash<const READ: usize = 4, const WRITE: usize = 4, const ERASE: usize = SECTOR_SIZE> {
    bytes: Vec<u8>,
    writes: usize,
    fail_at: usize,
}

impl<const READ: usize, const WRITE: usize, const ERASE: usize> RawFlash<READ, WRITE, ERASE> {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            writes: 0,
            fail_at: 0,
        }
    }

    fn check(&self, offset: u32, len: usize, align: usize) -> Result<usize, NorFlashErrorKind> {
        let at = offset as usize;
        if !at.is_multiple_of(align) || !len.is_multiple_of(align) {
            return Err(NorFlashErrorKind::NotAligned);
        }
        if at + len > self.bytes.len() {
            return Err(NorFlashErrorKind::OutOfBounds);
        }
        Ok(at)
    }
}

impl<const READ: usize, const WRITE: usize, const ERASE: usize> ErrorType
    for RawFlash<READ, WRITE, ERASE>
{
    type Error = NorFlashErrorKind;
}

impl<const READ: usize, const WRITE: usize, const ERASE: usize> ReadNorFlash
    for RawFlash<READ, WRITE, ERASE>
{
    const READ_SIZE: usize = READ;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        let at = self.check(offset, bytes.len(), READ)?;
        bytes.copy_from_slice(&self.bytes[at..at + bytes.len()]);
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.bytes.len()
    }
}

impl<const READ: usize, const WRITE: usize, const ERASE: usize> NorFlash
    for RawFlash<READ, WRITE, ERASE>
{
    const WRITE_SIZE: usize = WRITE;
    const ERASE_SIZE: usize = ERASE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        let len = (to - from) as usize;
        let at = self.check(from, len, ERASE)?;
        self.bytes[at..at + len].fill(0xFF);
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let at = self.check(offset, bytes.len(), WRITE)?;
        self.writes += 1;
        let failing = self.writes == self.fail_at;
        let n = if failing {
            bytes.len() / 2
        } else {
            bytes.len()
        };
        for (slot, &b) in self.bytes[at..].iter_mut().zip(&bytes[..n]) {
            *slot &= b;
        }
        // Any driver error will do; the MCU keeps running afterwards.
        if failing {
            Err(NorFlashErrorKind::Other)
        } else {
            Ok(())
        }
    }
}

impl<const READ: usize, const WRITE: usize, const ERASE: usize> MultiwriteNorFlash
    for RawFlash<READ, WRITE, ERASE>
{
}

fn read_all<F: MultiwriteNorFlash, const S: usize>(
    log: &mut NorLog<F, SECTORS, S>,
) -> Vec<(u64, Vec<u8>)> {
    let mut scratch = [0u8; 256];
    let mut out = Vec::new();
    log.iter_records(&mut scratch, |seq, payload| {
        out.push((seq, payload.to_vec()));
    })
    .unwrap();
    out
}

/// Cuts power during `NEW` appended to `base`, once per write byte count `0..=96` and once
/// during the first sector erase, then checks the remounted log. At most `may_drop` of the
/// oldest records may go (the sector a rollover erases); the newest must stay.
fn check_every_cut(base: &MemFlash<SECTORS, SECTOR_SIZE, TOTAL>, may_drop: usize, case: &str) {
    const NEW: &[u8] = b"power-cut-probe-payload-12345";
    let before = read_all(&mut NorLog::<_, SECTORS, SECTOR_SIZE>::mount(base.clone(), 0).unwrap());
    let next_seq = before.last().unwrap().0 + 1;

    for cut in (0..=96).map(Some).chain([None]) {
        let mut faulting = FaultingFlash::new(base.clone());
        match cut {
            Some(budget) => faulting.arm_write_cut(budget),
            None => faulting.arm_erase_cut(0),
        }
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(faulting, 0).unwrap();
        let appended = log.append(NEW).is_ok();
        let mut log =
            NorLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release().into_inner(), 0).unwrap();
        let mut after = read_all(&mut log);

        if appended {
            assert_eq!(
                after.pop(),
                Some((next_seq, NEW.to_vec())),
                "{case} {cut:?}"
            );
        }
        assert!(
            before.ends_with(&after),
            "{case} {cut:?}: lost or changed records"
        );
        assert!(
            after.len() + may_drop >= before.len(),
            "{case} {cut:?}: lost too much"
        );
        assert_eq!(
            after.last(),
            before.last(),
            "{case} {cut:?}: newest record lost"
        );

        // The recovered log keeps working across another remount.
        let seq = log.append(b"after-recovery").unwrap();
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release(), 0).unwrap();
        let last = read_all(&mut log).pop();
        assert_eq!(
            last,
            Some((seq, b"after-recovery".to_vec())),
            "{case} {cut:?}"
        );
    }
}

#[test]
fn survives_a_power_cut_at_every_byte_of_an_append() {
    // Mid-sector: 12 records of 21 bytes (unaligned, so padding is exercised) leave room in
    // sector 2 for the next append, so nothing may be lost.
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    for i in 0u8..12 {
        log.append(&[i; 21]).unwrap();
    }
    check_every_cut(&log.release(), 0, "mid-sector");

    // Rollover: fill until all 4 sectors are used and the active one is full, so the next
    // append erases the oldest sector (5 records) and writes its header first.
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    let mut i = 0u8;
    loop {
        log.append(&[i; 21]).unwrap();
        i += 1;
        let stats = log.stats();
        if stats.generation >= 4 && stats.write_cursor + 52 > SECTOR_SIZE {
            break;
        }
    }
    let base = log.release();
    let rolled = {
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(base.clone(), 0).unwrap();
        log.append(b"probe").unwrap();
        log.stats().generation
    };
    assert_eq!(
        rolled, 5,
        "the probe append must roll over into a used sector"
    );
    check_every_cut(&base, 5, "rollover");
}

#[test]
fn a_flipped_bit_never_yields_a_wrong_record_number_or_payload() {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    let mut want = BTreeMap::new();
    for i in 0u8..6 {
        let payload = vec![i; 13];
        want.insert(log.append(&payload).unwrap(), payload);
    }
    let raw = log.release().raw().to_vec();

    // Flip each bit of the sector header and of all six records, one at a time. A damaged
    // record may disappear, but nothing may come back under a wrong number or with wrong data.
    let used = SECTOR_HEADER_LEN + 6 * record_slot_len(13);
    for byte in 0..used {
        for bit in 0..8 {
            let mut bytes = raw.clone();
            bytes[byte] ^= 1 << bit;
            let mut log =
                NorLog::<_, SECTORS, SECTOR_SIZE>::mount(<RawFlash>::new(bytes), 0).unwrap();
            for (seq, payload) in read_all(&mut log) {
                assert_eq!(
                    want.get(&seq),
                    Some(&payload),
                    "byte {byte} bit {bit}: record {seq} came back wrong"
                );
            }
        }
    }
}

#[test]
fn repeated_power_cuts_cost_only_the_torn_records() {
    const BIG: usize = 4096;
    let flash = MemFlash::<SECTORS, BIG, { SECTORS * BIG }>::new();
    let mut log = NorLog::<_, SECTORS, BIG>::mount(flash, 0).unwrap();
    for i in 0u8..100 {
        log.append(&[i; 32]).unwrap();
    }
    let mut flash = log.release();
    let want = read_all(&mut NorLog::<_, SECTORS, BIG>::mount(flash.clone(), 0).unwrap());
    let erases = *flash.erase_counts();

    // 20 boots in a row, each losing power part-way through an append (the 32-byte record
    // takes 52 bytes: header, payload or commit marker). Each recovery runs on the next boot.
    for boot in 0..20 {
        let mut faulting = FaultingFlash::new(flash);
        faulting.arm_write_cut(1 + boot * 5 % 51);
        let mut log = NorLog::<_, SECTORS, BIG>::mount(faulting, 0).unwrap();
        assert!(log.append(&[0xAB; 32]).is_err());
        let mut log = NorLog::<_, SECTORS, BIG>::mount(log.release().into_inner(), 0).unwrap();
        assert_eq!(read_all(&mut log), want, "boot {boot}");
        flash = log.release();
    }
    assert_eq!(
        *flash.erase_counts(),
        erases,
        "recovery must not erase a sector"
    );
    let mut log = NorLog::<_, SECTORS, BIG>::mount(flash, 0).unwrap();
    assert_eq!(log.append(b"after the cuts").unwrap(), 101);
}

/// A device on an empty battery: it starts, loses power while it writes its first record, and
/// starts again, far more often than there is space for torn records.
#[test]
fn a_thousand_power_cuts_in_a_row_keep_the_records_and_their_numbers() {
    // First with sectors to spare, then with all of them in use.
    for records in [10u64, 200] {
        let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
        for i in 0..records {
            log.append(&i.to_le_bytes()).unwrap();
        }
        let mut flash = log.release();
        let before =
            read_all(&mut NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash.clone(), 0).unwrap());

        for boot in 0..1000 {
            let mut faulting = FaultingFlash::new(flash);
            // Mount's recovery, the rotation and the append write up to 112 bytes; the erase of
            // a sector is cut now and then too.
            if boot % 7 == 3 {
                faulting.arm_erase_cut(0);
            }
            faulting.arm_write_cut(1 + boot * 5 % 27);
            if let Ok(mut log) = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(&mut faulting, 0) {
                assert!(log.append(&[0xAB; 8]).is_err());
            }
            flash = faulting.into_inner();
            let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash.clone(), 0).unwrap();
            assert_eq!(log.stats().next_seq, records + 1, "boot {boot}");
            let after = read_all(&mut log);
            assert!(before.ends_with(&after), "boot {boot}: wrong records");
            // One sector of the oldest records has to make space, and no more than that.
            assert!(
                after.len() + 9 >= before.len(),
                "boot {boot}: {} left",
                after.len()
            );
        }
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
        assert_eq!(log.append(b"after the cuts").unwrap(), records + 1);
    }
}

#[test]
fn power_cut_while_recovering_a_torn_record_loses_nothing() {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    for i in 0u8..5 {
        log.append(&[i; 13]).unwrap();
    }
    let want = read_all(&mut log);
    // Tear a 40-byte append after its header and 34 payload bytes.
    let mut faulting = FaultingFlash::new(log.release());
    faulting.arm_write_cut(50);
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(faulting, 0).unwrap();
    assert!(log.append(&[0x11; 40]).is_err());
    let torn = log.release().into_inner();

    // The next boot zeroes 52 bytes to recover; cut it after every possible byte count.
    for budget in 0..=56 {
        let mut faulting = FaultingFlash::new(torn.clone());
        faulting.arm_write_cut(budget);
        let recovered = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(&mut faulting, 0).is_ok();
        assert_eq!(recovered, budget >= 52, "budget {budget}");
        let after_cut = faulting.into_inner();

        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(after_cut, 0).unwrap();
        assert_eq!(read_all(&mut log), want, "budget {budget}");
        assert_eq!(log.append(b"next").unwrap(), 6, "budget {budget}");
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release(), 0).unwrap();
        assert_eq!(read_all(&mut log).last().unwrap(), &(6, b"next".to_vec()));
    }
}

#[test]
fn appends_after_a_failed_write_are_kept() {
    // Mount formats with one write; each append writes header, payload, commit marker. Write 15
    // is the payload of the 5th append: it stops half-way with an error.
    let mut flash = <RawFlash>::new(vec![0xFF; TOTAL]);
    flash.fail_at = 1 + 4 * 3 + 2;
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    let mut acked = BTreeMap::new();
    let mut failed = 0;
    for i in 0u8..15 {
        let payload = vec![i; 13];
        match log.append(&payload) {
            Ok(seq) => {
                acked.insert(seq, payload);
            }
            Err(_) => failed += 1,
        }
    }
    assert_eq!((failed, acked.len()), (1, 14));
    assert_eq!(
        read_all(&mut log).into_iter().collect::<BTreeMap<_, _>>(),
        acked
    );
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release(), 0).unwrap();
    assert_eq!(
        read_all(&mut log).into_iter().collect::<BTreeMap<_, _>>(),
        acked
    );
}

#[test]
fn round_robin_wear_leveling_keeps_erase_spread_at_most_one() {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
    for i in 0u32..500 {
        log.append(&i.to_le_bytes()).unwrap();
    }
    let (min_e, max_e) = log.flash().wear_spread();
    assert!(min_e >= 5, "expected multiple full wraps, got min={min_e}");
    assert!(
        max_e - min_e <= 1,
        "wear leveling violated: min={min_e}, max={max_e}"
    );
}

/// Every payload length has to work with drivers that read whole words only, as `esp-storage`
/// does, and with drivers that read and write single bytes.
#[test]
fn every_payload_length_comes_back_on_word_and_byte_drivers() {
    fn check<F: MultiwriteNorFlash>(flash: F) {
        const BIG: usize = 4096;
        let mut log = NorLog::<_, SECTORS, BIG>::mount(flash, 0).unwrap();
        let mut newest = [0u8; 256];
        for len in 0..=48usize {
            let payload: Vec<u8> = (0..len).map(|i| u8::try_from(i + len).unwrap()).collect();
            let seq = log.append(&payload).unwrap();
            assert_eq!(log.latest(&mut newest).unwrap(), Some((seq, len)));
            assert_eq!(newest[..len], payload);
        }
        assert_eq!(read_all(&mut log).len(), 49);
    }
    check(<RawFlash<4, 4, 4096>>::new(vec![0xFF; SECTORS * 4096]));
    check(<RawFlash<1, 1, 4096>>::new(vec![0xFF; SECTORS * 4096]));
    // A sector of the log may also be several erase units of the chip.
    check(<RawFlash<1, 4, 1024>>::new(vec![0xFF; SECTORS * 4096]));
}

/// The log lives in one partition: nothing before or after it may change, whatever is in it.
#[test]
fn never_touches_flash_outside_its_own_part() {
    const START: usize = 3 * SECTOR_SIZE;
    let mut bytes = vec![0x5A; START + TOTAL + 2 * SECTOR_SIZE];
    let start = u32::try_from(START).unwrap();
    for _ in 0..3 {
        let mut log =
            NorLog::<_, SECTORS, SECTOR_SIZE>::mount(<RawFlash>::new(bytes), start).unwrap();
        for i in 0u8..60 {
            log.append(&[i; 21]).unwrap();
        }
        let want = read_all(&mut log);
        bytes = log.release().bytes;
        let mut log =
            NorLog::<_, SECTORS, SECTOR_SIZE>::mount(<RawFlash>::new(bytes), start).unwrap();
        assert_eq!(read_all(&mut log), want);
        bytes = log.release().bytes;
    }
    assert!(bytes[..START].iter().all(|&b| b == 0x5A));
    assert!(bytes[START + TOTAL..].iter().all(|&b| b == 0x5A));
}

#[test]
fn refuses_a_flash_it_does_not_fit_and_leaves_it_alone() {
    fn refused<F: MultiwriteNorFlash<Error = NorFlashErrorKind>>(mut flash: F, start: u32) {
        assert_eq!(
            NorLog::<_, SECTORS, SECTOR_SIZE>::mount(&mut flash, start).err(),
            Some(LogError::InvalidGeometry)
        );
        let mut word = [0u8; 8];
        for at in (0..flash.capacity()).step_by(8) {
            flash.read(u32::try_from(at).unwrap(), &mut word).unwrap();
            assert_eq!(word, [0x5A; 8], "changed at {at}");
        }
    }
    let bytes = |len: usize| vec![0x5A; len];
    // Too small, past the end, not on an erase boundary, and an end above 4 GiB.
    refused(<RawFlash>::new(bytes(TOTAL - SECTOR_SIZE)), 0);
    refused(<RawFlash>::new(bytes(TOTAL)), 256);
    refused(<RawFlash>::new(bytes(2 * TOTAL)), 128);
    refused(<RawFlash>::new(bytes(TOTAL)), u32::MAX - 255);
    // Erases more than one sector of the log at a time, or writes 8 bytes at least.
    refused(<RawFlash<4, 4, 512>>::new(bytes(2 * TOTAL)), 0);
    refused(<RawFlash<4, 8>>::new(bytes(TOTAL)), 0);
    refused(<RawFlash<8, 4>>::new(bytes(TOTAL)), 0);
}

/// A power cut as the `MultiwriteNorFlash` contract describes it: in the interrupted write, any
/// of the bits that should become 0 may or may not have done so. An interrupted erase leaves
/// anything at all in the sector.
struct Undefined {
    flash: RawFlash,
    /// Operations left before the cut.
    left: usize,
    random: u64,
}

impl Undefined {
    fn random_byte(&mut self) -> u8 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random.to_le_bytes()[4]
    }
}

impl ErrorType for Undefined {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for Undefined {
    const READ_SIZE: usize = 4;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.flash.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.flash.capacity()
    }
}

impl NorFlash for Undefined {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        if self.left == 0 {
            for at in from as usize..to as usize {
                // Some bits are erased already, some are not, and a few have neither value.
                let byte = self.random_byte();
                self.flash.bytes[at] |= byte;
                if byte < 8 {
                    self.flash.bytes[at] = self.random_byte();
                }
            }
            return Err(NorFlashErrorKind::Other);
        }
        self.left -= 1;
        self.flash.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if self.left == 0 {
            let torn: Vec<u8> = bytes.iter().map(|&b| b | self.random_byte()).collect();
            self.flash.write(offset, &torn)?;
            return Err(NorFlashErrorKind::Other);
        }
        self.left -= 1;
        self.flash.write(offset, bytes)
    }
}

impl MultiwriteNorFlash for Undefined {}

/// A driver that fails now and then, while the device keeps running. The failed operation did
/// some of its work, or even all of it.
struct Flaky {
    flash: RawFlash,
    random: u64,
    one_in: u64,
}

impl Flaky {
    fn below(&mut self, n: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 16) % n
    }

    /// How many of `len` bytes the next operation gets done if it fails.
    fn failure(&mut self, len: usize) -> Option<usize> {
        let words = len as u64 / 4;
        (self.below(self.one_in) == 0).then(|| 4 * usize::try_from(self.below(words + 1)).unwrap())
    }
}

impl ErrorType for Flaky {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for Flaky {
    const READ_SIZE: usize = 4;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.flash.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.flash.capacity()
    }
}

impl NorFlash for Flaky {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        if let Some(done) = self.failure((to - from) as usize) {
            self.flash.bytes[from as usize..from as usize + done].fill(0xFF);
            return Err(NorFlashErrorKind::Other);
        }
        self.flash.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if let Some(done) = self.failure(bytes.len()) {
            self.flash.write(offset, &bytes[..done])?;
            return Err(NorFlashErrorKind::Other);
        }
        self.flash.write(offset, bytes)
    }
}

impl MultiwriteNorFlash for Flaky {}

proptest! {
    /// After every append, failed or not, the log shows the newest acknowledged records and
    /// nothing else, and `live_records` counts them right.
    #[test]
    fn a_failing_driver_does_not_confuse_the_log(
        random in 1u64..,
        one_in in 3u64..30,
        lengths in proptest::collection::vec(0usize..40, 1..120)
    ) {
        // Formatting has to work; the failures start after it.
        let blank = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(<RawFlash>::new(vec![0xFF; TOTAL]), 0);
        let flash = Flaky { flash: blank.unwrap().release(), random, one_in };
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
        let mut acked: Vec<(u64, Vec<u8>)> = Vec::new();
        for (step, len) in lengths.into_iter().enumerate() {
            let payload = vec![u8::try_from(step).unwrap(); len];
            if let Ok(seq) = log.append(&payload) {
                prop_assert_eq!(seq, acked.len() as u64 + 1);
                acked.push((seq, payload));
            }
            let got = read_all(&mut log);
            prop_assert!(acked.ends_with(&got), "step {}: {:?}", step, got);
            prop_assert_eq!(got.last(), acked.last());
            prop_assert_eq!(log.stats().live_records, got.len(), "step {}", step);
        }
    }

    /// Boots in a row, each ending in a cut that leaves undefined bits behind. No record may
    /// come back wrong, no number may be used twice, and every acknowledged record has to be
    /// there, except in the oldest sector, which may have been erased for new ones.
    #[test]
    fn undefined_bits_after_a_cut_never_yield_a_wrong_record(
        cuts in proptest::collection::vec((0usize..40, 1u64..), 1..60)
    ) {
        let mut flash = <RawFlash>::new(vec![0xFF; TOTAL]);
        let mut tried: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
        // The acknowledged records, each with the generation of its sector.
        let mut acked: BTreeMap<u64, (Vec<u8>, u32)> = BTreeMap::new();
        for (left, random) in cuts {
            let mut cut = Undefined { flash, left, random };
            if let Ok(mut log) = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(&mut cut, 0) {
                loop {
                    let next = log.stats().next_seq;
                    let payload = next.wrapping_mul(random).to_le_bytes()[..usize::try_from(random % 9).unwrap()].to_vec();
                    // A cut in the last write may leave a complete record without an answer.
                    tried.entry(next).or_default().push(payload.clone());
                    match log.append(&payload) {
                        Ok(seq) => {
                            let generation = log.stats().generation;
                            prop_assert!(acked.insert(seq, (payload, generation)).is_none());
                        }
                        Err(_) => break,
                    }
                }
            }
            flash = cut.flash;
            let copy = <RawFlash>::new(flash.bytes.clone());
            let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(copy, 0).unwrap();
            let got = read_all(&mut log);
            for (seq, payload) in &got {
                prop_assert!(tried.get(seq).is_some_and(|all| all.contains(payload)));
            }
            prop_assert!(got.windows(2).all(|pair| pair[0].0 < pair[1].0));
            let stats = log.stats();
            prop_assert_eq!(stats.live_records, got.len());
            for (seq, (payload, generation)) in &acked {
                prop_assert!(*seq < stats.next_seq);
                if generation + u32::try_from(SECTORS).unwrap() > stats.generation + 1 {
                    prop_assert!(got.contains(&(*seq, payload.clone())), "record {} is lost", seq);
                }
            }
            // A cut in the last write may leave a complete record without an answer. From now on
            // it counts.
            for (seq, payload) in got {
                acked.entry(seq).or_insert((payload, 0));
            }
        }
    }

    #[test]
    fn matches_reference_ring_across_random_appends_and_remounts(
        ops in proptest::collection::vec(
            (proptest::collection::vec(any::<u8>(), 0..48), any::<bool>()),
            1..80
        )
    ) {
        let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
        let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
        let mut expected_all: VecDeque<(u64, Vec<u8>)> = VecDeque::new();

        for (payload, do_remount) in ops {
            let seq = log.append(&payload).unwrap();
            expected_all.push_back((seq, payload));
            if do_remount {
                let raw = log.release();
                log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(raw, 0).unwrap();
            }
        }

        let got = read_all(&mut log);
        prop_assert!(!got.is_empty());
        // Live records on flash must be an exact contiguous suffix of all appended records.
        let tail_start = expected_all.len() - got.len();
        for (idx, (seq, bytes)) in got.iter().enumerate() {
            let (exp_seq, exp_bytes) = &expected_all[tail_start + idx];
            prop_assert_eq!(seq, exp_seq);
            prop_assert_eq!(bytes, exp_bytes);
        }
    }
}
