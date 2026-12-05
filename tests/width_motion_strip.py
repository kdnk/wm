# Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
from contextlib import contextmanager
import json
from pathlib import Path
import select
import subprocess
import time


def scheduled_commands(operations, *, from_dispatch):
    previous = time.monotonic()
    for delay, operation in operations:
        time.sleep(max(0, previous + delay - time.monotonic()) if from_dispatch else delay)
        previous = time.monotonic()
        yield operation


@contextmanager
def record_widths(frame):
    x, y, width, height = frame
    probe = subprocess.Popen(
        ["xcrun", "swift", str(Path(__file__).with_name("width-motion-strip.swift")),
         str(x + width / 2), str(y + height / 2)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )
    try:
        if not select.select([probe.stdout], [], [], 30)[0]:
            raise AssertionError("The magenta fixture stripe was not visible on the display")
        bounds = [float(v) for v in probe.stdout.readline().split()]
        assert len(bounds) == 2, "ScreenCaptureKit did not capture the fixture display"
        result = {"display_x": bounds}
        yield result
        output, _ = probe.communicate(input="stop\n", timeout=8)
        assert probe.returncode == 0, "ScreenCaptureKit recording failed"
        result["widths"] = json.loads(output)
    finally:
        if probe.poll() is None:
            probe.kill()
            probe.wait()


def check_widths(record, initial_frame, final_frame, reversed_motion):
    widths = record["widths"]
    left, right = record["display_x"]

    def visible_width(frame):
        return max(0, min(right, frame[0] + frame[2]) - max(left, frame[0]))

    assert widths and min(widths) > 0, "The fixture stripe disappeared during the transition"
    for observed, frame in [(widths[0], initial_frame), (widths[-1], final_frame)]:
        assert abs(observed - visible_width(frame)) <= 10, (
            f"Painted width {observed} disagrees with the native endpoint {frame}"
        )
    lo, hi = min(widths), max(widths)
    interior = {w for w in widths if lo + 1 < w < hi - 1}
    assert hi - lo > 10 and len(interior) >= 3, (
        f"No visible resize through intermediate widths ({lo}..{hi}, {len(interior)} interior)"
    )
    if reversed_motion:
        assert abs(widths[-1] - widths[0]) <= 2, "Painted reversal did not return to its start"
        turn = max(range(len(widths)), key=lambda i: abs(widths[i] - widths[0]))
        assert interior.intersection(widths[:turn]) and interior.intersection(widths[turn + 1:]), (
            "Painted width jumped on one leg of the reversal"
        )
    else:
        assert abs(widths[-1] - widths[0]) > 10, "Painted resize did not reach a new width"
