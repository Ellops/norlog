//! A log in its own partition. Every start checks all records, then the chip appends as fast as
//! it can and reports each record that is safely stored.
//!
//! `scripts/reset_test_esp32c3.py` resets the chip at random moments and reads the reports.

#![no_std]
#![no_main]

use esp_backtrace as _;
use esp_bootloader_esp_idf::partitions::{PARTITION_TABLE_MAX_LEN, read_partition_table};
use esp_println::println;
use esp_storage::FlashStorage;
use norlog::{MAX_RECORD_PAYLOAD, NorLog};

esp_bootloader_esp_idf::esp_app_desc!();

const SECTORS: usize = 8;
const SECTOR_SIZE: usize = 4096;

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    let mut flash = FlashStorage::new(peripherals.FLASH);

    // The place of the log comes from the partition table (partitions.csv), not from the code.
    let mut table = [0; PARTITION_TABLE_MAX_LEN];
    let partition = read_partition_table(&mut flash, &mut table)
        .expect("partition table")
        .iter()
        .find(|entry| entry.label_as_str() == "norlog")
        .expect("no partition named norlog: flash with --partition-table partitions.csv");
    let mut region = partition.as_flash_region(&mut flash);
    let part = region.as_nor_flash().expect("the partition is encrypted");
    let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(part, 0).expect("mount");

    let (mut scratch, mut expected) = ([0; MAX_RECORD_PAYLOAD], [0; MAX_RECORD_PAYLOAD]);
    let (mut first, mut last, mut wrong) = (0, 0, 0);
    let kept = log
        .iter_records(&mut scratch, |seq, data| {
            if first == 0 {
                first = seq;
            } else if seq != last + 1 {
                wrong += 1; // a gap
            }
            last = seq;
            if data != payload(seq, &mut expected) {
                wrong += 1;
            }
        })
        .expect("read");
    println!("start kept={kept} first={first} last={last} wrong={wrong}");

    loop {
        let next = log.stats().next_seq;
        let seq = log.append(payload(next, &mut expected)).expect("append");
        println!("stored {seq}");
    }
}

/// The content of record `seq`: 0 to 256 bytes that follow from its number, so that the chip can
/// check a record without a copy of it.
fn payload(seq: u64, buf: &mut [u8; MAX_RECORD_PAYLOAD]) -> &[u8] {
    let mut state = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for byte in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state.to_le_bytes()[3];
    }
    &buf[..(state % 257) as usize]
}
