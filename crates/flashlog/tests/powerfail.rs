use std::collections::{BTreeMap, VecDeque};

use flashlog::format::{record_slot_len, SECTOR_HEADER_LEN};
use flashlog::{FaultingFlash, FlashError, FlashLog, MemFlash, NorFlash};
use proptest::prelude::*;

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 256;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

/// Plain RAM flash without the `1 -> 0` check, so tests can mount damaged bytes.
struct RawFlash {
    bytes: Vec<u8>,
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
        let dst = self
            .bytes
            .get_mut(offset..offset + data.len())
            .ok_or(FlashError::OutOfBounds)?;
        for (slot, &b) in dst.iter_mut().zip(data) {
            *slot &= b;
        }
        Ok(())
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

fn read_all<F: NorFlash>(log: &mut FlashLog<F, SECTORS, SECTOR_SIZE>) -> Vec<(u64, Vec<u8>)> {
    let mut scratch = [0u8; 256];
    let mut out = Vec::new();
    log.iter_records(&mut scratch, |seq, payload| {
        out.push((seq, payload.to_vec()));
    })
    .unwrap();
    out
}

#[test]
fn survives_power_cut_at_every_single_byte_offset_during_append() {
    // Seed a log with committed records across more than one sector.
    let mut base_flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut base_log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(base_flash).unwrap();
    for i in 0u8..12 {
        let payload = [i; 21]; // unaligned length tests padding + alignment
        base_log.append(&payload).unwrap();
    }
    base_flash = base_log.release();

    let mut clean_mount = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(base_flash.clone()).unwrap();
    let expected_before = read_all(&mut clean_mount);
    assert!(expected_before.len() >= 6);
    let last_seq_before = expected_before.last().unwrap().0;

    // Try cutting power after EVERY byte budget from 0 through 96 during a new append (incl. rollover!).
    let new_payload = b"power-cut-probe-payload-12345";
    for budget in 0..96 {
        let mut ff = FaultingFlash::new(base_flash.clone());
        ff.arm_write_cut(budget);
        let mut fl = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(ff).unwrap();
        let append_res = fl.append(new_payload);
        let survived_flash = fl.release().into_inner();

        let mut recovered = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(survived_flash).unwrap();
        let after = read_all(&mut recovered);

        if append_res.is_ok() {
            let last = after.last().unwrap();
            assert_eq!(last.0, last_seq_before + 1);
            assert_eq!(last.1.as_slice(), new_payload);
        } else {
            // Every record committed before the cut must still be present and intact
            // (a rollover may drop the oldest sector if erase ran before the cut).
            for (seq, bytes) in &after {
                let orig = expected_before.iter().find(|(s, _)| s == seq);
                assert!(
                    orig.is_some(),
                    "budget={budget} introduced phantom seq={seq}"
                );
                assert_eq!(
                    &orig.unwrap().1,
                    bytes,
                    "budget={budget} corrupted seq={seq}"
                );
            }
            // Subsequent writes must succeed cleanly after recovery.
            let next_seq = recovered.append(b"after-recovery").unwrap();
            let mut latest_buf = [0u8; 64];
            let (lseq, llen) = recovered.latest(&mut latest_buf).unwrap().unwrap();
            assert_eq!(lseq, next_seq);
            assert_eq!(&latest_buf[..llen], b"after-recovery");
        }
    }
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
            let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(RawFlash { bytes }).unwrap();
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
