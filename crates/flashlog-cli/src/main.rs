#![forbid(unsafe_code)]
//! Host torture-test, wear-leveling audit, and throughput benchmark CLI for `flashlog`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Instant;

use clap::{Parser, Subcommand};
use flashlog::{FaultingFlash, FlashError, FlashLog, MemFlash, NorFlash};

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
    /// Run a chain of boots, each ending in a power cut, and check every acknowledged record.
    Torture {
        /// Number of boots, each with one power cut.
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

type Faulting = FaultingFlash<SECTORS, SECTOR_SIZE, TOTAL>;
type Flash = MemFlash<SECTORS, SECTOR_SIZE, TOTAL>;

/// Shared handle, so the flash contents survive a power cut that makes `mount` fail.
#[derive(Clone)]
struct Shared(Rc<RefCell<Faulting>>);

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

/// Deterministic 64-bit LCG, so every run cuts at the same places.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 33) % n as u64).unwrap_or(0)
    }
}

#[derive(Default)]
struct Tally {
    in_append_write: usize,
    in_erase: usize,
    in_mount_recovery: usize,
    appends_acked: usize,
    wrong_data: usize,
    gaps: usize,
    newest_missing: usize,
    seq_reused: usize,
    recovery_erases: u32,
    retained_sum: usize,
}

fn run_torture(cuts: usize) {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABE);
    let mut flash = Flash::new();
    let mut acked: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut tally = Tally::default();

    // A chain of boots on one flash part. Each boot arms one power cut (in a write after a
    // random byte count, or in the next sector erase), then appends until the cut hits. The
    // torn state goes to the next boot unrecovered, so cuts also land inside mount's recovery.
    for _ in 0..cuts {
        let mut faulting = Faulting::new(flash.clone());
        let erase_cut = rng.below(5) == 0;
        if erase_cut {
            faulting.arm_erase_cut(0);
        } else {
            faulting.arm_write_cut(rng.below(400));
        }
        let shared = Shared(Rc::new(RefCell::new(faulting)));
        match FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(shared.clone()) {
            Err(_) => tally.in_mount_recovery += 1,
            Ok(mut log) => loop {
                let len = rng.below(65);
                let payload: Vec<u8> = (0..len)
                    .map(|_| u8::try_from(rng.below(256)).unwrap_or(0))
                    .collect();
                match log.append(&payload) {
                    Ok(seq) => {
                        tally.appends_acked += 1;
                        if acked.insert(seq, payload).is_some() {
                            tally.seq_reused += 1;
                        }
                    }
                    Err(_) if erase_cut => break tally.in_erase += 1,
                    Err(_) => break tally.in_append_write += 1,
                }
            },
        }
        flash = shared.0.borrow().clone().into_inner();

        // Check a clean remount of this state; the next boot still gets the torn one.
        let erases_before: u32 = flash.erase_counts().iter().sum();
        let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash.clone()).expect("remount");
        let erased: u32 = log.flash().erase_counts().iter().sum::<u32>() - erases_before;
        if !acked.is_empty() {
            // Recovering from a cut must not cost an erase (and the oldest sector's records).
            tally.recovery_erases += erased;
        }
        let mut scratch = [0u8; 256];
        let mut got: Vec<(u64, Vec<u8>)> = Vec::new();
        log.iter_records(&mut scratch, |seq, data| got.push((seq, data.to_vec())))
            .expect("read back");
        if got.iter().any(|(seq, data)| acked.get(seq) != Some(data)) {
            tally.wrong_data += 1;
        }
        if let (Some(first), Some(last)) = (got.first(), got.last()) {
            if acked.range(first.0..=last.0).count() != got.len() {
                tally.gaps += 1;
            }
        }
        if got.last().map(|(seq, _)| seq) != acked.keys().next_back() {
            tally.newest_missing += 1;
        }
        tally.retained_sum += got.len();
    }

    let erases: u32 = flash.erase_counts().iter().sum();
    println!("power_cuts:             {cuts}");
    println!("  during_append_write:  {}", tally.in_append_write);
    println!("  during_sector_erase:  {}", tally.in_erase);
    println!("  during_mount_recovery:{:>6}", tally.in_mount_recovery);
    println!("appends_acknowledged:   {}", tally.appends_acked);
    println!("sector_erases:          {erases}");
    println!("recovery_erases:        {}", tally.recovery_erases);
    println!(
        "avg_records_retained:   {}",
        tally.retained_sum / cuts.max(1)
    );
    println!("wrong_data:             {}", tally.wrong_data);
    println!("gaps:                   {}", tally.gaps);
    println!("newest_missing:         {}", tally.newest_missing);
    println!("seq_reused:             {}", tally.seq_reused);
    let failures = tally.wrong_data
        + tally.gaps
        + tally.newest_missing
        + tally.seq_reused
        + tally.recovery_erases as usize;
    assert_eq!(failures, 0, "{failures} failed checks");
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
