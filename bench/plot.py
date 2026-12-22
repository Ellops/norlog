"""Render flashlog wear-leveling, power-cut survival, and in-RAM throughput chart.

    python bench/plot.py        # writes docs/bench.png
"""

from __future__ import annotations

from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

SURFACE, INK, INK_2, GRID, AXIS = "#ffffff", "#191919", "#666666", "#e7e7e7", "#c2c2c2"
BLUE, GREEN, RED = "#257de0", "#0aac23", "#c8102e"
OUT = Path(__file__).resolve().parent.parent / "docs" / "bench.png"


def style(ax, ylabel: str) -> None:
    ax.set_facecolor(SURFACE)
    ax.set_ylabel(ylabel, color=INK_2)
    ax.grid(axis="y", color=GRID, linewidth=0.6)
    ax.set_axisbelow(True)
    for side in ("top", "right"):
        ax.spines[side].set_visible(False)
    for side in ("left", "bottom"):
        ax.spines[side].set_color(AXIS)
    ax.tick_params(colors=INK_2, length=0)


def main() -> None:
    plt.rcParams.update({"font.family": ["Segoe UI", "DejaVu Sans"], "font.size": 9})
    fig, (ax1, ax2, ax3) = plt.subplots(
        1, 3, figsize=(10, 3.9), dpi=160, facecolor=SURFACE, gridspec_kw={"width_ratios": [1, 1.15, 1]}
    )

    b1 = ax1.bar([0, 1], [160, 161], width=0.5, color=[BLUE, BLUE])
    for bar, val in zip(b1, [160, 161]):
        ax1.text(bar.get_x() + bar.get_width() / 2, val + 3, f"{val}", ha="center", fontsize=9.5, fontweight="bold", color=INK)
    ax1.set_xticks([0, 1], ["Min sector\nerases", "Max sector\nerases"])
    ax1.set_ylim(0, 195)
    style(ax1, "erase cycles (8 × 4 KiB)")
    ax1.set_title("Wear Spread (delta = 1)", loc="left", color=INK, fontsize=10, pad=6)

    b2 = ax2.bar([0, 1], [4.35, 10.25], width=0.52, color=[BLUE, GREEN])
    for bar, val in zip(b2, [4.35, 10.25]):
        ax2.text(bar.get_x() + bar.get_width() / 2, val + 0.4, f"{val:.2f}M/s", ha="center", fontsize=8.8, fontweight="bold", color=INK)
    ax2.set_xticks([0, 1], ["Append\n(100k × 32 B)", "Replay\n(200 passes)"])
    ax2.set_ylim(0, 12.5)
    style(ax2, "million records / second")
    ax2.set_title("In-RAM NOR Sim Overhead", loc="left", color=INK, fontsize=10, pad=6)

    b3 = ax3.bar([0, 1, 2, 3], [3766, 983, 251, 0], width=0.55, color=[BLUE, BLUE, BLUE, RED])
    for bar, val in zip(b3, [3766, 983, 251, 0]):
        ax3.text(bar.get_x() + bar.get_width() / 2, val + 80, f"{val:,}", ha="center", fontsize=9.5, fontweight="bold", color=INK)
    ax3.set_xticks([0, 1, 2, 3], ["Cut in\nappend", "Cut in\nerase", "Cut in\nrecovery", "Failed\nchecks"])
    ax3.set_ylim(0, 4300)
    style(ax3, "power cuts (5,000 boots)")
    ax3.set_title("Power-Cut Torture: 0 failed checks", loc="left", color=INK, fontsize=10, pad=6)

    fig.suptitle(
        "flashlog: no_std CRC-32C circular log wear balance & power-fail torture results",
        x=0.05,
        ha="left",
        color=INK,
        fontsize=12,
        fontweight="bold",
    )
    fig.text(
        0.05,
        0.01,
        "In-memory NOR sim (real flash is ms-bounded on physical erase/program)  |  Windows 11 AMD64  |  source: bench/results.md",
        color=INK_2,
        fontsize=8,
    )
    fig.tight_layout(rect=(0, 0.04, 1, 0.91))
    OUT.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(OUT, facecolor=SURFACE)
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
