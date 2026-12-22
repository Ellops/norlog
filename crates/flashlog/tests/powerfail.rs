use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use flashlog::format::{record_slot_len, SECTOR_HEADER_LEN};
use flashlog::{FaultingFlash, FlashError, FlashLog, MemFlash, NorFlash};
use proptest::prelude::*;

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 256;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

/// Plain RAM flash without the `1 -> 0` check (like real parts), so tests can mount damaged
/// bytes. Write number `fail_at` (1-based; 0 = never) stops half-way and returns an error.
struct RawFlash {
    bytes: Vec<u8>,
    writes: usize,
    fail_at: usize,
}

impl RawFlash {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            writes: 0,
            fail_at: 0,
        }
    }
}

impl NorFlash for RawFlash {
    const WRITE_ALIGN: usize = 4;

    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), FlashError> {
        let src = self
            .bytes
            .get(offset..offset + buf.len())
            .ok_or(FlashError::OutOfBounds)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        self.writes += 1;
        let failing = self.writes == self.fail_at;
        let dst = self
            .bytes
            .get_mut(offset..offset + data.len())
            .ok_or(FlashError::OutOfBounds)?;
        let n = if failing { data.len() / 2 } else { data.len() };
        for (slot, &b) in dst.iter_mut().zip(&data[..n]) {
            *slot &= b;
        }
        // Any driver error will do; the MCU keeps running afterwards.
        if failing {
            Err(FlashError::OutOfBounds)
        } else {
            Ok(())
        }
    }

    fn erase_sector(&mut self, sector: usize) -> Result<(), FlashError> {
        let start = sector * SECTOR_SIZE;
        self.bytes
            .get_mut(start..start + SECTOR_SIZE)
            .ok_or(FlashError::InvalidSector)?
            .fill(0xFF);
        Ok(())
    }
}

/// Shared handle, so a test keeps the flash contents when a power cut makes `mount` fail.
#[derive(Clone)]
struct Shared(Rc<RefCell<FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>>>);

impl NorFlash for Shared {
    const WRITE_ALIGN: usize = 4;

    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), FlashError> {
        self.0.borrow_mut().read(offset, buf)
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
        self.0.borrow_mut().write(offset, data)
    }

    fn erase_sector(&mut self, sector: usize) -> Result<(), FlashError> {
        self.0.borrow_mut().erase_sector(sector)
    }
}

fn read_all<F: NorFlash, const S: usize>(log: &mut FlashLog<F, SECTORS, S>) -> Vec<(u64, Vec<u8>)> {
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
    let before = read_all(&mut FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(base.clone()).unwrap());
    let next_seq = before.last().unwrap().0 + 1;

    for cut in (0..=96).map(Some).chain([None]) {
        let mut faulting = FaultingFlash::new(base.clone());
        match cut {
            Some(budget) => faulting.arm_write_cut(budget),
            None => faulting.arm_erase_cut(0),
        }
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(faulting).unwrap();
        let appended = log.append(NEW).is_ok();
        let mut log =
            FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release().into_inner()).unwrap();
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
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release()).unwrap();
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
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
    for i in 0u8..12 {
        log.append(&[i; 21]).unwrap();
    }
    check_every_cut(&log.release(), 0, "mid-sector");

    // Rollover: fill until all 4 sectors are used and the active one is full, so the next
    // append erases the oldest sector (5 records) and writes its header first.
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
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
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(base.clone()).unwrap();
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
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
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
            let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(RawFlash::new(bytes)).unwrap();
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
    let mut log = FlashLog::<_, SECTORS, BIG>::mount(flash).unwrap();
    for i in 0u8..100 {
        log.append(&[i; 32]).unwrap();
    }
    let mut flash = log.release();
    let want = read_all(&mut FlashLog::<_, SECTORS, BIG>::mount(flash.clone()).unwrap());
    let erases = *flash.erase_counts();

    // 20 boots in a row, each losing power part-way through an append (the 32-byte record
    // takes 52 bytes: header, payload or commit marker). Each recovery runs on the next boot.
    for boot in 0..20 {
        let mut faulting = FaultingFlash::new(flash);
        faulting.arm_write_cut(1 + boot * 5 % 51);
        let mut log = FlashLog::<_, SECTORS, BIG>::mount(faulting).unwrap();
        assert!(log.append(&[0xAB; 32]).is_err());
        let mut log = FlashLog::<_, SECTORS, BIG>::mount(log.release().into_inner()).unwrap();
        assert_eq!(read_all(&mut log), want, "boot {boot}");
        flash = log.release();
    }
    assert_eq!(
        *flash.erase_counts(),
        erases,
        "recovery must not erase a sector"
    );
    let mut log = FlashLog::<_, SECTORS, BIG>::mount(flash).unwrap();
    assert_eq!(log.append(b"after the cuts").unwrap(), 101);
}

#[test]
fn power_cut_while_recovering_a_torn_record_loses_nothing() {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
    for i in 0u8..5 {
        log.append(&[i; 13]).unwrap();
    }
    let want = read_all(&mut log);
    // Tear a 40-byte append after its header and 34 payload bytes.
    let mut faulting = FaultingFlash::new(log.release());
    faulting.arm_write_cut(50);
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(faulting).unwrap();
    assert!(log.append(&[0x11; 40]).is_err());
    let torn = log.release().into_inner();

    // The next boot zeroes 52 bytes to recover; cut it after every possible byte count.
    for budget in 0..=56 {
        let mut faulting = FaultingFlash::new(torn.clone());
        faulting.arm_write_cut(budget);
        let shared = Shared(Rc::new(RefCell::new(faulting)));
        let recovered = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(shared.clone()).is_ok();
        assert_eq!(recovered, budget >= 52, "budget {budget}");
        let after_cut = shared.0.borrow().clone().into_inner();

        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(after_cut).unwrap();
        assert_eq!(read_all(&mut log), want, "budget {budget}");
        assert_eq!(log.append(b"next").unwrap(), 6, "budget {budget}");
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release()).unwrap();
        assert_eq!(read_all(&mut log).last().unwrap(), &(6, b"next".to_vec()));
    }
}

#[test]
fn appends_after_a_failed_write_are_kept() {
    // Mount formats with one write; each append writes header, payload, commit marker. Write 15
    // is the payload of the 5th append: it stops half-way with an error.
    let mut flash = RawFlash::new(vec![0xFF; TOTAL]);
    flash.fail_at = 1 + 4 * 3 + 2;
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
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
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(log.release()).unwrap();
    assert_eq!(
        read_all(&mut log).into_iter().collect::<BTreeMap<_, _>>(),
        acked
    );
}

#[test]
fn round_robin_wear_leveling_keeps_erase_spread_at_most_one() {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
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

proptest! {
    #[test]
    fn matches_reference_ring_across_random_appends_and_remounts(
        ops in proptest::collection::vec(
            (proptest::collection::vec(any::<u8>(), 0..48), any::<bool>()),
            1..80
        )
    ) {
        let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
        let mut expected_all: VecDeque<(u64, Vec<u8>)> = VecDeque::new();

        for (payload, do_remount) in ops {
            let seq = log.append(&payload).unwrap();
            expected_all.push_back((seq, payload));
            if do_remount {
                let raw = log.release();
                log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(raw).unwrap();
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
