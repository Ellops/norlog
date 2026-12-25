#![no_std]
#![forbid(unsafe_code)]
//! Zero-allocation `#![no_std]` power-fail-safe NOR-flash circular record log
//! with CRC-32C integrity and round-robin wear leveling.
//!
//! It runs on every driver with the [`embedded_storage`] traits `NorFlash` and
//! `MultiwriteNorFlash`, for example `esp-storage`, `embassy-rp` and `embassy-nrf`.
//!
//! # Example
//!
//! ```
//! use norlog::{MemFlash, NorLog};
//!
//! const SECTORS: usize = 4;
//! const SECTOR_SIZE: usize = 256;
//! let flash: MemFlash<SECTORS, SECTOR_SIZE, { SECTORS * SECTOR_SIZE }> = MemFlash::new();
//! let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();
//! let seq = log.append(b"boot ok").unwrap();
//! assert_eq!(seq, 1);
//!
//! let mut scratch = [0_u8; 64];
//! let mut count = 0;
//! log.iter_records(&mut scratch, |_seq, payload| {
//!     assert_eq!(payload, b"boot ok");
//!     count += 1;
//! }).unwrap();
//! assert_eq!(count, 1);
//! ```
//!
//! On a chip, pass the flash driver and the start address of the log. The log erases what it
//! finds there, so take the address from your partition table.

pub mod crc;
pub mod flash;
pub mod format;
pub mod log;

pub use embedded_storage;
pub use flash::{FaultingFlash, FlashError, MemFlash};
pub use log::{LogError, LogStats, NorLog, MAX_RECORD_PAYLOAD};
