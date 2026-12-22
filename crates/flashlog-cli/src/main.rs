#![forbid(unsafe_code)]
//! Host torture-test, wear-leveling audit, and throughput benchmark CLI for `flashlog`.

use std::time::Instant;

use clap::{Parser, Subcommand};
use flashlog::{FaultingFlash, FlashLog, MemFlash};

const SECTORS: usize = 8;
const SECTOR_SIZE: usize = 4096;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

#[derive(Parser)]
#[command(
    name = "flashlog",
    version,
    about = "Power-fail torture test, wear-leveling audit and benchmark for flashlog"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run randomized power-cut torture cycles verifying zero corruption of committed data.
    Torture {
        /// Number of power-cut scenarios to run.
        #[arg(long, default_value_t = 5000)]
        cuts: usize,
    },
    /// Benchmark append and replay throughput on a 32 KiB 8-sector NOR flash simulator.
    Bench {
        /// Number of 32-byte records to append.
        #[arg(long, default_value_t = 100_000)]
        records: usize,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Torture { cuts } => run_torture(cuts),
        Commands::Bench { records } => run_bench(records),
    }
}

fn run_torture(cuts: usize) {
    let mut seed: u64 = 0xDEAD_BEEF_CAFE_BABEu64;
    let mut next_rand = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        seed
    };

    let mut base = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(base).expect("mount");
    let mut ground_truth: std::collections::BTreeMap<u64, Vec<u8>> =
        std::collections::BTreeMap::new();

    for i in 0..300u64 {
        let len = usize::try_from(next_rand() % 64).unwrap_or(16) + 1;
        let payload: Vec<u8> = (0..len)
            .map(|j| u8::try_from((i + j as u64) & 0xFF).unwrap_or(0))
            .collect();
        let seq = log.append(&payload).expect("seed append");
        ground_truth.insert(seq, payload);
    }
    base = log.release();

    let mut survived = 0usize;
    let mut corruptions = 0usize;
    let mut scratch = [0u8; 256];

    for cut in 0..cuts {
        let budget = usize::try_from(next_rand() % 120).unwrap_or(0);
        let len = usize::try_from(next_rand() % 80).unwrap_or(24) + 1;
        let payload: Vec<u8> = (0..len)
            .map(|j| u8::try_from((cut + j) & 0xFF).unwrap_or(0))
            .collect();

        let mut ff = FaultingFlash::new(base.clone());
        ff.arm_write_cut(budget);
        let mut fl = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(ff).expect("mount faulting");
        let res = fl.append(&payload);
        let after_flash = fl.release().into_inner();

        let mut recovered =
            FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(after_flash).expect("remount after cut");
        let mut ok = true;
        recovered
            .iter_records(&mut scratch, |seq, data| {
                if let Some(expected) = ground_truth.get(&seq) {
                    if expected.as_slice() != data {
                        ok = false;
                    }
                } else if res.is_ok() {
                    if data != payload.as_slice() {
                        ok = false;
                    }
                } else {
                    ok = false;
                }
            })
            .expect("iter after cut");

        if ok {
            survived += 1;
        } else {
            corruptions += 1;
        }
    }

    println!("power_cuts_tested:  {cuts}");
    println!("survived:           {survived}");
    println!("corruptions:        {corruptions}");
    assert_eq!(corruptions, 0, "detected {corruptions} corruptions!");
}

fn run_bench(records: usize) {
    let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
    let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).expect("mount");
    let payload = [0x42u8; 32];

    let t_append = Instant::now();
    for _ in 0..records {
        log.append(&payload).expect("append");
    }
    let append_elapsed = t_append.elapsed();

    let mut scratch = [0u8; 256];
    let mut replayed = 0usize;
    let t_replay = Instant::now();
    let passes = 200usize;
    for _ in 0..passes {
        replayed += log
            .iter_records(&mut scratch, |_seq, _data| {})
            .expect("iter");
    }
    let replay_elapsed = t_replay.elapsed();

    let (min_e, max_e) = log.flash().wear_spread();
    let stats = log.stats();

    #[allow(clippy::cast_precision_loss)]
    let append_ops = records as f64 / append_elapsed.as_secs_f64();
    #[allow(clippy::cast_precision_loss)]
    let replay_ops = replayed as f64 / replay_elapsed.as_secs_f64();

    println!("geometry:           {SECTORS} sectors x {SECTOR_SIZE} B ({TOTAL} B total)");
    println!("records_appended:   {records}");
    println!(
        "append_ms:          {:.2}",
        append_elapsed.as_secs_f64() * 1000.0
    );
    println!("append_per_s:       {append_ops:.0}");
    println!("live_retained:      {}", stats.live_records);
    println!("replay_records_tot: {replayed}");
    println!("replay_per_s:       {replay_ops:.0}");
    println!("wear_min_erases:    {min_e}");
    println!("wear_max_erases:    {max_e}");
    println!("wear_delta:         {}", max_e - min_e);
}
