#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
//! Zero-allocation `#![no_std]` power-fail-safe NOR-flash circular record log
//! with CRC-32C integrity and round-robin wear leveling.
//!
//! # Example
//!
//! ```
//! use flashlog::{FlashLog, MemFlash};
//!
//! const SECTORS: usize = 4;
//! const SECTOR_SIZE: usize = 256;
//! let flash: MemFlash<SECTORS, SECTOR_SIZE, { SECTORS * SECTOR_SIZE }> = MemFlash::new();
//! let mut log = FlashLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();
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

pub mod crc;
pub mod flash;
pub mod format;
pub mod log;

pub use flash::{FaultingFlash, FlashError, MemFlash, NorFlash};
pub use log::{FlashLog, LogError, LogStats, MAX_RECORD_PAYLOAD};
