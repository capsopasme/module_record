#!/usr/bin/env python3
"""Evaluates recctl's VAD integration and segmenter against TEN VAD's labelled testset.

  scripts/eval-vad.py RECCTL_BINARY TESTSET_DIR [--vad tenvad|energy]

Frame level: `recctl vad` probabilities (hop 256) thresholded at 0.5 vs the .scv labels.
Stored audio: `recctl segments` with the default (shipping) parameters — how much labelled
speech ends up in the recording (recall) and how much of the stored audio is non-speech.
"""
import subprocess
import sys
from pathlib import Path


def labels(scv: Path):
    f = scv.read_text().strip().split(",")
    return [(float(f[i]), float(f[i + 1]), int(f[i + 2])) for i in range(1, len(f) - 2, 3)]


def is_speech(lab, t):
    for s, e, v in lab:
        if s <= t < e:
            return v == 1
    return False


def overlap(segs, lab):
    sp = sum(e - s for s, e, v in lab if v == 1)
    covered = 0.0
    for a, b in segs:
        for s, e, v in lab:
            if v == 1:
                covered += max(0.0, min(b, e) - max(a, s))
    stored = sum(b - a for a, b in segs)
    return sp, covered, stored


def main():
    exe, tdir = sys.argv[1], Path(sys.argv[2])
    extra = sys.argv[3:]
    tp = fp = fn = tn = 0
    sp_total = cov_total = stored_total = dur_total = 0.0
    for wav in sorted(tdir.glob("*.wav")):
        lab = labels(wav.with_suffix(".scv"))
        out = subprocess.run([exe, "vad", str(wav), *extra], capture_output=True, text=True, check=True).stdout
        for line in out.splitlines():
            t, p = map(float, line.split())
            truth = is_speech(lab, t + 0.008)
            pred = p >= 0.5
            tp += truth and pred
            fp += (not truth) and pred
            fn += truth and not pred
            tn += (not truth) and not pred
        seg = subprocess.run([exe, "segments", str(wav), *extra], capture_output=True, text=True, check=True).stdout
        segs = [tuple(map(float, l.split()[:2])) for l in seg.splitlines() if not l.startswith("#")]
        sp, cov, stored = overlap(segs, lab)
        sp_total += sp
        cov_total += cov
        stored_total += stored
        dur_total += lab[-1][1]
    prec = tp / max(tp + fp, 1)
    rec = tp / max(tp + fn, 1)
    f1 = 2 * prec * rec / max(prec + rec, 1e-9)
    print(f"frames: precision {prec:.3f} recall {rec:.3f} F1 {f1:.3f} accuracy {(tp + tn) / (tp + tn + fp + fn):.3f}")
    print(
        f"stored: {cov_total / sp_total * 100:.1f}% of labelled speech kept; "
        f"stored audio {stored_total:.0f}s of {dur_total:.0f}s input "
        f"({stored_total / dur_total * 100:.0f}%), {(stored_total - cov_total) / max(stored_total, 1e-9) * 100:.0f}% of it non-speech"
    )


if __name__ == "__main__":
    main()
