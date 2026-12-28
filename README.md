# norlog

A zero-allocation, `#![no_std]`, `#![forbid(unsafe_code)]` **power-fail-safe NOR-flash circular record log** in Rust with CRC-32C integrity and strict round-robin wear leveling. Its only dependency is [`embedded-storage`](https://crates.io/crates/embedded-storage), the traits that flash drivers share.

Designed for microcontrollers where sensor buffers or event logs must survive sudden brownouts and power cuts without heap allocation (`alloc` is **not** required).

| Chip | Driver | |
|---|---|---|
| ESP32 family | `esp-storage`, or a partition from `esp-bootloader-esp-idf` | tried on an ESP32-C3 ([example](https://github.com/Ellops/norlog/tree/main/examples/esp32c3)), and in the driver's own PC emulation |
| RP2040, RP235x | `embassy-rp` | has the traits, not tried |
| nRF52 | `embassy-nrf` | has the traits, not tried |
| STM32 | `embassy-stm32` | **no**: the driver does not allow a second write to the same word |

![norlog wear spread, in-RAM NOR throughput, and a 5,000-cut power-fail torture run with 0 failed checks](https://raw.githubusercontent.com/Ellops/norlog/main/docs/bench.png)

*Regenerate the chart with `python bench/plot.py`.*

## On-Flash Format

- **Sector header (16 B):** `FLG2` magic | `generation: u32` | `sector_idx: u16` | reserved `u16` | `CRC-32C`
- **Record slot (4-byte aligned):**
  1. `RecordHeader` (16 B): `tag: "RL"` | `len: u16` | `seq: u64` | `crc32c: u32`, where the CRC covers the tag, length, sequence number and payload
  2. `payload` padded to 4-byte boundary with `0xFF`
  3. `COMMIT_MARKER` (4 B: `A5 5A 3C C3`), written **last** so a torn write prior to commit never looks valid.

On `mount()`, `norlog` validates sector headers and walks valid records in ascending generation order. If a power cut left part of a record at the end of the active sector, it zeroes those bytes (NOR flash can always clear bits to 0) and keeps writing after them; readers skip zeroed words. The first zeroed word is written last, so a second cut during recovery is harmless. A power cut therefore loses only the record being written, not an older sector.

Torn records take up space like whole ones. A sector that holds nothing else is erased and used again, so even a thousand cuts in a row, as an empty battery makes them, cost at most the oldest sector, and the numbers go on.

## Usage

```bash
cargo add norlog             # the log, for firmware or a computer
cargo install norlog-cli     # the torture test and benchmark, on your computer
```

```rust
use norlog::{MemFlash, NorLog};

const SECTORS: usize = 4;
const SECTOR_SIZE: usize = 4096;
const TOTAL: usize = SECTORS * SECTOR_SIZE;

let flash = MemFlash::<SECTORS, SECTOR_SIZE, TOTAL>::new();
let mut log = NorLog::<_, SECTORS, SECTOR_SIZE>::mount(flash, 0).unwrap();

let seq = log.append(b"temp=27.3,vib=0.14").unwrap();
assert_eq!(seq, 1);

let mut buf = [0u8; 256];
log.iter_records(&mut buf, |s, data| {
    // Process each committed record in order without heap allocation.
    let _ = (s, data);
}).unwrap();
```

`MemFlash` is the simulator for tests. On a chip, pass the flash driver and the address where the log starts:

```rust,ignore
// 32 KiB at 0x11_0000. The log erases what it finds there, so take the address from your
// partition table. At address 0, most chips keep the bootloader.
let mut log = NorLog::<_, 8, 4096>::mount(flash, 0x11_0000)?;
```

The driver needs the `embedded-storage` traits `NorFlash` and `MultiwriteNorFlash`, because recovery zeroes words that are already written. Pass `&mut flash` to keep the driver for other uses.

[`examples/esp32c3`](https://github.com/Ellops/norlog/tree/main/examples/esp32c3) finds its partition by name, checks all records at every start and appends. `scripts/reset_test_esp32c3.py` resets the chip at random moments meanwhile.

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
- Power cuts as the `MultiwriteNorFlash` contract describes them: any bit of the interrupted write may or may not be cleared, and an interrupted erase leaves anything. 100,000 random chains of cuts: no wrong record, no number used twice, and every acknowledged record there, except in the oldest sector.
- 1,000 power cuts in a row, each during the first append after a start.
- A driver that returns errors at random while the device keeps running, in 20,000 random runs: readers see the acknowledged records and nothing else.
- `esp-storage` 0.11 in its PC emulation: 200 mounts and 3,400 records of 0 to 256 bytes.
- A real ESP32-C3, reset 500 times at random moments while it stored about 85,000 records (`scripts/reset_test_esp32c3.py`): no wrong record, no gap, every reported record still there.
- The raw flash of that chip after 150 more resets, read by a separate Python script: 94 had left a sector erased and without its header, 21 a record half written. The next start zeroed exactly the bytes of the torn record each time.
- `proptest` state-machine equivalence against a reference ring buffer across arbitrary appends and remounts.
- Host torture harness (`norlog torture --cuts 5000`): a chain of 5,000 boots on one flash part, each ending in a power cut: 3,743 during an append, 1,007 during a sector erase, 250 during mount's own recovery. After every boot, a clean remount checked the 60,071 acknowledged appends: **0 wrong records, 0 gaps, the newest record always present, no number reused, no sector erased to recover**.
- Wear leveling: **min 160 / max 161 erases (`delta = 1`)** after 100,000 appends on 8 × 4 KiB sectors.
- Full benchmark table in [`bench/results.md`](https://github.com/Ellops/norlog/blob/main/bench/results.md).

## Limits

- `MAX_RECORD_PAYLOAD` is `256` bytes (uses fixed stack staging to stay completely allocation-free).
- The flash has to write units of 4 bytes or less, and allow a second write to the same word. Flash with error correction, as in many STM32, allows neither.
- nRF52 chips allow two writes per word between erases. Normal use and one recovery need two; a power cut during a recovery needs a third for a few words.
- Blocking drivers only, no `embedded-storage-async`.
- `latest()` currently scans from oldest to newest sector; a reverse active-sector hint could speed up tail reads on large partitions.
- No encryption at rest.
- The number and size of the sectors belong to the data. A later firmware may add sectors at the end. With fewer sectors or another sector size, `mount` finds only a part of the records.
- A damaged bit inside a committed record is rejected by its CRC, but readers stop there, so the rest of that sector's records stay hidden (never returned wrong) until rotation erases the sector. If such damage sits in the active sector with more data after it, mount rolls to the next sector, erasing the oldest one, and gives out the numbers of the hidden records again. A damaged sector header hides the whole sector.
- No real flash chip has been through a power-cut test yet. The resets of the ESP32-C3 stop the program, but the flash chip keeps its power and finishes the page or sector it is working on.

## License

[MIT](https://github.com/Ellops/norlog/blob/main/LICENSE)
