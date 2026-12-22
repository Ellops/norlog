# Measured Benchmarks & Torture Results — `flashlog`

Measured on Windows 11 (AMD64), Ryzen 3 3200G, release build (`flashlog`), against the strict in-memory NOR-flash simulator (`8 sectors × 4,096 B = 32 KiB`, 4-byte write alignment, `1 -> 0` bit-clear enforcement), 2026-12-22.

## Power-Cut Torture Test

`flashlog torture --cuts 5000` runs 5,000 boots in a row on one flash part. Each boot arms one power cut (in a write after 0 to 399 bytes, or in the next sector erase) and appends random 0 to 64 byte records until the cut hits. The torn state goes to the next boot unrecovered. After every boot, a clean remount checks every record against what was acknowledged. The run is seeded, so it cuts at the same places every time.

| Measure | Result |
| :--- | ---: |
| Power cuts during an append write | 3,766 |
| Power cuts during a sector erase | 983 |
| Power cuts during mount's recovery | 251 |
| Appends acknowledged | 60,886 |
| Records retained after a boot (average) | 528 |
| Wrong records / gaps / newest record missing / numbers reused | **0 / 0 / 0 / 0** |
| Sectors erased to recover from a cut | **0** |

The same run on the 0.1.0 code fails: 4,919 recoveries erased a sector, and the log kept 24 records on average.

## Simulator Throughput & Wear Leveling (`32 B` payloads)

| Metric | Measured Value |
| :--- | ---: |
| Records appended | 100,000 |
| Append throughput (in-RAM NOR sim, best of 7 runs) | **4.35M records/s** |
| Live records retained at end | 550 |
| Replay records scanned (200 passes) | 110,000 |
| Replay throughput (in-RAM NOR sim, best of 7 runs) | **10.25M records/s** |
| Min / Max sector erases | **160 / 161** (`delta = 1`) |

The 0.1.0 code, measured in the same session, did 6.25M appends/s and 17.18M replayed records/s. Since then the checksum covers each record's header as well, and readers skip zeroed words.

*Note: real hardware NOR flash is bounded by physical page-program and sector-erase latencies (typically tens of milliseconds per 4 KiB erase). These numbers measure the protocol, CRC-32C, and wear-leveling logic overhead only.*

Reproduce with:

```bash
cargo build --release -j 2 --bin flashlog
flashlog torture --cuts 5000
flashlog bench --records 100000
```
