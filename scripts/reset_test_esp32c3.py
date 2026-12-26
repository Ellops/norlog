"""Reset an ESP32-C3 at random moments while it writes the log, and check what it kept.

    pip install pyserial
    cd examples/esp32c3 && cargo run --release      # flash it, then close the monitor
    python scripts/reset_test_esp32c3.py COM4 500

The arguments are the serial port and the number of resets. The chip appends all the time, so the
test wears the 32 KiB of the partition. Flash chips are rated for about 100,000 erases per sector.

A reset stops the program in the middle of a record or before an erase, but the flash chip keeps
its power and finishes the page or sector it is working on. So this is not the same as a power cut.
"""

import random
import re
import sys
import time

import serial

START = re.compile(rb"start kept=(\d+) first=(\d+) last=(\d+) wrong=(\d+)")
STORED = re.compile(rb"stored (\d+)\r?\n")


def reset(port):
    for rts in (True, False):
        port.rts = rts
        port.dtr = False  # Windows sends the new RTS only together with DTR
        if rts:
            time.sleep(0.05)
            port.reset_input_buffer()


def main():
    name, resets = sys.argv[1], int(sys.argv[2])
    rng = random.Random(1)
    port = serial.Serial(None, 115200, timeout=0.02)
    port.port = name
    port.dtr = port.rts = False
    port.open()

    before, newest, kept_total = None, 0, 0
    for number in range(resets):
        reset(port)
        text, began, end = b"", time.monotonic(), None
        while end is None or time.monotonic() < end:
            text += port.read(4096)
            if end is None and (start := START.search(text)):
                kept, first, last, wrong = map(int, start.groups())
                if wrong:
                    sys.exit(f"reset {number}: {wrong} wrong records or gaps: {start[0].decode()}")
                if last < newest:
                    sys.exit(f"reset {number}: record {newest} was stored, the newest is {last}")
                before = last if before is None else before
                kept_total += kept
                end = time.monotonic() + rng.uniform(0.0, 0.4)
            if b"panicked" in text or (end is None and time.monotonic() - began > 5):
                sys.exit(f"reset {number}: no start report\n{text[-600:].decode(errors='replace')}")
        stored = STORED.findall(text)
        newest = int(stored[-1]) if stored else last
    print(f"{resets} resets, {newest - before} records stored, {kept_total // resets} kept on average")
    print("no wrong record, no gap, every reported record still there")


if __name__ == "__main__":
    main()
