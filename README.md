# norlog

A zero-allocation, `#![no_std]`, `#![forbid(unsafe_code)]`, zero-dependency **power-fail-safe NOR-flash circular record log** in Rust with CRC-32C integrity and strict round-robin wear leveling.

Designed for microcontrollers (**ESP32-C3**, **STM32 / ARM Cortex-M**, **RP2040**) where sensor buffers or event logs must survive sudden brownouts and power cuts without heap allocation (`alloc` is **not** required).

![norlog wear spread, in-RAM NOR throughput, and a 5,000-cut power-fail torture run with 0 failed checks](docs/bench.png)

*Regenerate the chart with `python bench/plot.py`.*

## On-Flash Format

- **Sector header (16 B):** `FLG2` magic | `generation: u32` | `sector_idx: u16` | reserved `u16` | `CRC-32C`
- **Record slot (4-byte aligned):**
  1. `RecordHeader` (16 B): `tag: "RL"` | `len: u16` | `seq: u64` | `crc32c: u32`, where the CRC covers the tag, length, sequence number and payload
  2. `payload` padded to 4-byte boundary with `0xFF`
  3. `COMMIT_MARKER` (4 B: `A5 5A 3C C3`), written **last** so a torn write prior to commit never looks valid.

On `mount()`, `norlog` validates sector headers and walks valid records in ascending generation order. If a power cut left part of a record at the end of the active sector, it zeroes those bytes (NOR flash can always clear bits to 0) and keeps writing after them; readers skip zeroed words. The first zeroed word is written last, so a second cut during recovery is harmless. A power cut therefore loses only the record being written, not an older sector.

## Usage

```bash
cargo add norlog
cargo install norlog-cli   # the torture test and benchmark, on your computer
```

```rust
use norlog::{MemFlash, NorLog};

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 4096;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash).unwrap();

let seq = log.append(b"temp=27.3,vib=0.14").unwrap();
assert_eq!(seq, 1);

let mut buf = [0u8; 256];
log.iter_records(&mut buf, |s, data| {
    // Process each committed record in order without heap allocation.
    let _ = (s, data);
}).unwrap();
```

Implement the 3-method [`NorFlash`](https://docs.rs/norlog/latest/norlog/trait.NorFlash.html) trait (`read`, `write`, `erase_sector`) for your MCU flash driver (`esp-storage`, `embassy-embedded-hal`, etc.).

## Verification & Cross-Compilation

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p norlog --target thumbv7em-none-eabihf
cargo check -p norlog --target riscv32imc-unknown-none-elf
```

Verified locally:
- Byte-by-byte power-cut test: a cut after every write byte count `0..=96` of an append and a cut during the sector erase, both mid-sector and on an append that rolls over into the oldest sector. Nothing but the oldest sector (when the rollover erased it) may be lost, and the newest record must stay.
- `proptest` state-machine equivalence against a reference ring buffer across arbitrary appends and remounts.
- Host torture harness (`norlog torture --cuts 5000`): a chain of 5,000 boots on one flash part, each ending in a power cut: 3,766 during an append, 983 during a sector erase, 251 during mount's own recovery. After every boot, a clean remount checked the 60,886 acknowledged appends: **0 wrong records, 0 gaps, the newest record always present, no number reused, no sector erased to recover**.
- Wear leveling: **min 160 / max 161 erases (`delta = 1`)** after 100,000 appends on 8 × 4 KiB sectors.
- Full benchmark table in [`bench/results.md`](bench/results.md).

## Limits

- `MAX_RECORD_PAYLOAD` is `256` bytes (uses fixed stack staging to stay completely allocation-free).
- `WRITE_ALIGN` is currently `4` bytes; NOR parts with larger program granules (e.g. 8 B or 16 B STM32H7 flash) would need configurable alignment constants.
- `latest()` currently scans from oldest to newest sector; a reverse active-sector hint could speed up tail reads on large partitions.
- No encryption at rest or hardware flash-driver bindings are bundled in `0.1.0`; those belong in the board crate.
- A damaged bit inside a committed record is rejected by its CRC, but readers stop there, so the rest of that sector's records stay hidden (never returned wrong) until rotation erases the sector. If such damage sits in the active sector with more data after it, mount rolls to the next sector, erasing the oldest one.
- Tested against a strict `1 -> 0` NOR simulator rather than physically cycling real flash silicon.

## License

[MIT](LICENSE)
