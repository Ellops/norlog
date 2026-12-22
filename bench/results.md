# Measured Benchmarks & Torture Results — `flashlog`

Measured on Windows 11 (AMD64), release build (`flashlog`), against the strict in-memory NOR-flash simulator (`8 sectors × 4,096 B = 32 KiB`, 4-byte write alignment, `1 -> 0` bit-clear enforcement).

## Power-Cut Torture Test

| Command | Cuts Tested | Survived | Corruptions |
| :--- | ---: | ---: | ---: |
| `flashlog torture --cuts 5000` | 5,000 | **5,000** | **0** |

## Simulator Throughput & Wear Leveling (`32 B` payloads)

| Metric | Measured Value |
| :--- | ---: |
| Records appended | 100,000 |
| Append elapsed | 16.00 ms |
| Append throughput (in-RAM NOR sim) | **6,250,859 records/s** |
| Live records retained at end | 550 |
| Replay records scanned (200 passes) | 110,000 |
| Replay throughput (in-RAM NOR sim) | **14,680,368 records/s** |
| Min / Max sector erases | **160 / 161** (`delta = 1`) |

*Note: real hardware NOR flash is bounded by physical page-program and sector-erase latencies (typically tens of milliseconds per 4 KiB erase). These numbers measure the protocol, CRC-32C, and wear-leveling logic overhead only.*

Reproduce with:

```bash
cargo build --release -j 2 --bin flashlog
flashlog torture --cuts 5000
flashlog bench --records 100000
```
