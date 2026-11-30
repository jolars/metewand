"""Plot verified gradient-norm observations exported from profile.yaml."""

import argparse
import csv
import json
from pathlib import Path

from matplotlib import pyplot as plt
from matplotlib.ticker import MultipleLocator


METHODS = {
    "gradient_descent": ("Gradient descent", "#2166AC", "-"),
    "coordinate_descent": ("Cyclic coordinate descent", "#A84E17", "--"),
}


def load_points(export):
    curves = {method: [] for method in METHODS}
    targets = set()
    with export.open(encoding="utf-8") as stream:
        for line in stream:
            row = json.loads(line)
            if (
                row["record_type"] != "observation"
                or row["metric_name"] != "/gradient_inf"
                or not (row["selected"] or row["attempt_state"] == "censored")
                or not row["valid"]
            ):
                continue
            context = row["provenance"]["data"]["context"]
            if context["analysis"]["benchmark"] != "least-squares-profile":
                continue
            method = context["comparison"]["implementation"]
            profile = row["profile"]
            targets.add(context["streaming_profile"]["policy"]["threshold"])
            curves[method].append({
                "implementation": method,
                "attempt_id": row["attempt_id"],
                "iteration": profile["work"]["iterations"],
                "active_time_ns": row["active_time_ns"],
                "gradient_inf": row["metric_value"],
                "stop_reason": profile["stop_reason"],
            })

    if len(targets) != 1:
        raise ValueError("Expected one shared gradient-norm target.")
    for method, points in curves.items():
        if len({point["attempt_id"] for point in points}) != 1:
            raise ValueError(f"Expected exactly one trajectory for {method}.")
        points.sort(key=lambda point: point["iteration"])
    return curves, targets.pop()


def plot(curves, target, output):
    plt.switch_backend("Agg")
    fig, ax = plt.subplots(figsize=(4.75, 2.85), layout="constrained")
    ax.set_yscale("log")
    ax.set_xlabel("Active wall time (ms)")
    ax.set_ylabel(r"Gradient norm $\|\nabla f(\beta)\|_\infty$")
    ax.xaxis.set_major_locator(MultipleLocator(5))
    ax.grid(color="#e5e8ec", linewidth=0.6)
    ax.set_axisbelow(True)
    ax.spines[["top", "right"]].set_visible(False)
    ax.axhline(target, color="#5e6770", linestyle=":", linewidth=1.1)
    ax.annotate("Accuracy target", (0.025, target), xycoords=ax.get_yaxis_transform(),
                xytext=(0, -3), textcoords="offset points", va="top",
                fontsize=8, color="#444d56")

    censored = False
    for method, points in curves.items():
        label, color, style = METHODS[method]
        times = [point["active_time_ns"] / 1e6 for point in points]
        norms = [point["gradient_inf"] for point in points]
        ax.plot(times, norms, style, color=color, label=label, linewidth=1.5,
                marker="o", markersize=3.5, markerfacecolor="white")
        if points[-1]["stop_reason"] and norms[-1] > target:
            ax.plot(times[-1], norms[-1], color=color, marker="x", markersize=7,
                    linestyle="none", label=None if censored else "Stopped above target")
            censored = True

    ax.legend(loc="upper right", frameon=False, fontsize=8.5)
    fig.savefig(output, dpi=360)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("export", type=Path, help="Metewand results.jsonl")
    parser.add_argument("output", type=Path, help="Path for the plot PNG")
    args = parser.parse_args()
    curves, target = load_points(args.export)
    plot(curves, target, args.output)
    points = [point for curve in curves.values() for point in curve]
    with args.output.with_suffix(".csv").open("w", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(
            stream, fieldnames=[*points[0], "target"], lineterminator="\n"
        )
        writer.writeheader()
        writer.writerows({**point, "target": target} for point in points)


if __name__ == "__main__":
    main()
