use std::collections::VecDeque;

use flashlog::{FaultingFlash, FlashLog, MemFlash};
use proptest::prelude::*;

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 256;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

fn read_all(
    log: &mut FlashLog<MemFlash<SECTORS, SECTOR_SIZE, TOTAL>, SECTORS, SECTOR_SIZE>,
) -> Vec<(u64, Vec<u8>)> {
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
