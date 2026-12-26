# Measured Benchmarks & Torture Results — `norlog`

Measured on Windows 11 (AMD64), Ryzen 3 3200G, release build (`norlog`), against the strict in-memory NOR-flash simulator (`8 sectors × 4,096 B = 32 KiB`, 4-byte write alignment, `1 -> 0` bit-clear enforcement), 2026-12-25 and 2026-12-26.

## Power-Cut Torture Test

`norlog torture --cuts 5000` runs 5,000 boots in a row on one flash part. Each boot arms one power cut (in a write after 0 to 399 bytes, or in the next sector erase) and appends random 0 to 64 byte records until the cut hits. The torn state goes to the next boot unrecovered. After every boot, a clean remount checks every record against what was acknowledged. The run is seeded, so it cuts at the same places every time.

| Measure | Result |
| :--- | ---: |
| Power cuts during an append write | 3,743 |
| Power cuts during a sector erase | 1,007 |
| Power cuts during mount's recovery | 250 |
| Appends acknowledged | 60,071 |
| Records retained after a boot (average) | 527 |
| Wrong records / gaps / newest record missing / numbers reused | **0 / 0 / 0 / 0** |
| Sectors erased to recover from a cut | **0** |

The same run on the 0.1.0 code fails: 4,919 recoveries erased a sector, and the log kept 24 records on average.

## Simulator Throughput & Wear Leveling (`32 B` payloads)

| Metric | Measured Value |
| :--- | ---: |
| Records appended | 100,000 |
| Append throughput (in-RAM NOR sim, best of 9 runs) | **4.21M records/s** |
| Live records retained at end | 550 |
| Replay records scanned (200 passes) | 110,000 |
| Replay throughput (in-RAM NOR sim, best of 9 runs) | **9.36M records/s** |
| Min / Max sector erases | **160 / 161** (`delta = 1`) |

The fixes of 2026-12-26 don't change the speed: 4.17M and 9.21M before them, 4.15M and 9.30M after, measured in turns.

Before the change to the `embedded-storage` traits, measured in turns in the same session: 4.55M appends/s and 11.31M replayed records/s. Payloads are now read in whole words, and every access is checked for alignment.

The 0.1.0 code did 6.25M and 17.18M on 2026-12-22, against 4.35M and 10.25M for its successor in that session. The difference is a checksum that covers each record's header as well, and readers that skip zeroed words.

*Note: real hardware NOR flash is bounded by physical page-program and sector-erase latencies (typically tens of milliseconds per 4 KiB erase). These numbers measure the protocol, CRC-32C, and wear-leveling logic overhead only.*

Reproduce with:

```bash
cargo build --release -j 2 --bin norlog
norlog torture --cuts 5000
norlog bench --records 100000
```
