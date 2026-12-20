#!/usr/bin/env python3
"""Synthetic offline rehearsal for the Eurorack listening experiment.

Stdlib only: no audio media, device reads, network, or builds. It constructs
JSON in the shapes written by `kj audio snapshot`, the MIDI history artifact,
the PCM KJPC manifest (v2), and `kj audio beats --json`, then checks the time
alignment described in docs/listening-lab.md.
"""

import argparse
import json
import math
import statistics
from pathlib import Path

NS_PER_S = 1_000_000_000
PULSES_PER_BEAT = 24
MIDI_HISTORY_MIME = "application/vnd.kaijutsu.midi-history+json"
PCM_WAV_MIME = "audio/wav"
SCALE = 1_000_000_000_000_000_000


def pcm_rate_nano_hz(time_map):
    return time_map["sample_rate"] * (1_000_000_000 + time_map.get("drift_ppb", 0))


def pcm_epoch_ns_at_frame(time_map, frame):
    anchor = time_map["anchor"]
    if frame >= anchor["frame"]:
        delta = frame - anchor["frame"]
        ns = delta * SCALE // pcm_rate_nano_hz(time_map)
        return anchor["epoch_ns"] + ns
    delta = anchor["frame"] - frame
    ns = delta * SCALE // pcm_rate_nano_hz(time_map)
    return max(0, anchor["epoch_ns"] - ns)


def pcm_frame_at_epoch_ns(time_map, epoch_ns):
    anchor = time_map["anchor"]
    if epoch_ns < anchor["epoch_ns"]:
        return None
    delta = epoch_ns - anchor["epoch_ns"]
    frames = delta * pcm_rate_nano_hz(time_map) // SCALE
    return anchor["frame"] + frames


def nearest_frame_for_epoch(time_map, epoch_ns):
    floor_frame = pcm_frame_at_epoch_ns(time_map, epoch_ns)
    if floor_frame is None:
        raise ValueError("epoch precedes the PCM time-map anchor")
    candidates = [floor_frame]
    if pcm_epoch_ns_at_frame(time_map, floor_frame) < epoch_ns:
        candidates.append(floor_frame + 1)
    return min(candidates, key=lambda f: abs(pcm_epoch_ns_at_frame(time_map, f) - epoch_ns))


def validate_snapshot_part(snapshot, part, mime):
    if part.get("mime") != mime:
        raise ValueError(f"part mime {part.get('mime')} != {mime}")
    if part.get("start_epoch_ns") >= part.get("end_epoch_ns"):
        raise ValueError("snapshot part window is inverted")
    if not isinstance(part.get("hash"), str) or len(part["hash"]) != 32:
        raise ValueError("snapshot part hash is not a 32-char CAS hash")
    if part.get("start_epoch_ns") < snapshot["start_epoch_ns"] or part.get("end_epoch_ns") > snapshot["end_epoch_ns"]:
        raise ValueError("snapshot part window lies outside the snapshot window")


def unpack_snapshot(snapshot):
    if snapshot.get("v") != 1 or snapshot.get("kind") != "audio-snapshot":
        raise ValueError("not a v1 audio-snapshot manifest")
    midi = [p for p in snapshot.get("parts", []) if p.get("mime") == MIDI_HISTORY_MIME]
    pcm = [p for p in snapshot.get("parts", []) if p.get("mime") == PCM_WAV_MIME]
    if len(midi) != 1 or len(pcm) != 1:
        raise ValueError(f"expected one MIDI and one PCM part, got {len(midi)} and {len(pcm)}")
    validate_snapshot_part(snapshot, midi[0], MIDI_HISTORY_MIME)
    validate_snapshot_part(snapshot, pcm[0], PCM_WAV_MIME)
    if not str(pcm[0].get("source", "")).startswith("pcm:"):
        raise ValueError("PCM part source does not start with pcm:")
    if str(midi[0].get("source", "")).startswith("pcm:"):
        raise ValueError("MIDI part source looks like a PCM source")
    if snapshot.get("pending"):
        raise ValueError(f"snapshot has pending parts: {snapshot['pending']}")
    kept_start = max(midi[0]["start_epoch_ns"], pcm[0]["start_epoch_ns"])
    kept_end = min(midi[0]["end_epoch_ns"], pcm[0]["end_epoch_ns"])
    if kept_start >= kept_end:
        raise ValueError("MIDI and PCM snapshot parts do not overlap")
    return midi[0], pcm[0], kept_start, kept_end


def validate_midi_artifact(artifact, part):
    if artifact.get("v") != 1 or artifact.get("kind") != "midi-history":
        raise ValueError("not a v1 midi-history artifact")
    if artifact.get("window_start_ns") != part["start_epoch_ns"] or artifact.get("window_end_ns") != part["end_epoch_ns"]:
        raise ValueError("MIDI artifact window disagrees with the snapshot part")
    window = artifact.get("window") or {}
    events = window.get("events")
    elapsed = window.get("event_elapsed_ns")
    if not isinstance(events, list) or not isinstance(elapsed, list) or len(events) != len(elapsed):
        raise ValueError("MIDI window events and event_elapsed_ns differ in length")
    if any(b < a for a, b in zip(elapsed, elapsed[1:])):
        raise ValueError("MIDI event_elapsed_ns moved backward")
    if window.get("source") != part["source"]:
        raise ValueError("MIDI window source disagrees with the snapshot part")
    return events, elapsed


def classify_midi(data):
    if not data:
        return "malformed", {}
    status = data[0]
    if status == 0xF8:
        return "clock", {}
    if status in (0xFA, 0xFB, 0xFC):
        return "transport", {"kind": {0xFA: "start", 0xFB: "continue", 0xFC: "stop"}[status]}
    if status == 0xF2:
        value = (data[1] | (data[2] << 7)) if len(data) >= 3 else None
        return "transport", {"kind": "song_position", "sixteenths": value}
    if status in (0xF0, 0xF7):
        return "sysex", {}
    if status >= 0xF0:
        return "other", {"status": status}
    kind = status & 0xF0
    channel = (status & 0x0F) + 1
    if kind in (0xC0, 0xD0):
        if len(data) < 2:
            return "malformed", {}
        return ("program" if kind == 0xC0 else "channel_pressure"), {"channel": channel, "data": data[1]}
    if kind not in (0x80, 0x90, 0xA0, 0xB0, 0xE0) or len(data) < 3:
        return "malformed", {}
    if kind == 0x80 or (kind == 0x90 and data[2] == 0):
        return "note_off", {"channel": channel, "note": data[1], "velocity": data[2]}
    if kind == 0x90:
        return "note_on", {"channel": channel, "note": data[1], "velocity": data[2]}
    if kind == 0xB0:
        return "cc", {"channel": channel, "controller": data[1], "value": data[2]}
    if kind == 0xA0:
        return "poly_pressure", {"channel": channel, "note": data[1], "pressure": data[2]}
    return "pitch_bend", {"channel": channel, "lsb": data[1], "msb": data[2]}


def split_midi(events, elapsed):
    categories = {
        "clock": [], "transport": [], "note_onsets": [], "note_offs": [],
        "cc": [], "other": [], "malformed": [],
    }
    for event, elapsed_ns in zip(events, elapsed):
        category, details = classify_midi(event.get("bytes", []))
        record = {"epoch_ns": event["epoch_ns"], "elapsed_ns": elapsed_ns}
        if category in ("note_on", "note_off", "cc"):
            record.update(details)
        if category == "note_on":
            categories["note_onsets"].append(record)
        elif category == "note_off":
            categories["note_offs"].append(record)
        elif category in ("transport", "cc"):
            record.update(details)
            categories[category].append(record)
        elif category in ("clock", "other", "malformed"):
            if details:
                record.update(details)
            categories[category].append(record)
        else:
            record.update(details)
            categories["other"].append(record)
    return categories


def fit_clock(clock_events, pulses_per_beat=PULSES_PER_BEAT):
    if len(clock_events) < 2:
        raise ValueError(f"need at least two MIDI clock pulses, saw {len(clock_events)}")
    times = [event["epoch_ns"] for event in clock_events]
    warnings = []
    if any(b <= a for a, b in zip(times, times[1:])):
        warnings.append("MIDI clock epoch_ns is not strictly increasing")
    diffs = [times[i + 1] - times[i] for i in range(len(times) - 1)]
    median_step = statistics.median(diffs)
    if median_step <= 0:
        raise ValueError("MIDI clock intervals are not positive")
    indices = [round((t - times[0]) / median_step) for t in times]
    if any(b <= a for a, b in zip(indices, indices[1:])):
        indices = list(range(len(times)))
        warnings.append("clock index fallback: sequential")
    missed = sum(b - a - 1 for a, b in zip(indices, indices[1:]))
    origin = times[0]
    ys = [float(t - origin) for t in times]
    xs = [float(i) for i in indices]
    n = len(xs)
    mean_x = sum(xs) / n
    mean_y = sum(ys) / n
    denom = sum((x - mean_x) ** 2 for x in xs)
    if denom == 0:
        raise ValueError("MIDI clock pulses all share one index")
    slope_ns = sum((x - mean_x) * (y - mean_y) for x, y in zip(xs, ys)) / denom
    intercept_ns = origin + mean_y - slope_ns * mean_x
    residuals = [y - (mean_y + slope_ns * (x - mean_x)) for x, y in zip(xs, ys)]
    rms_ns = math.sqrt(sum(r * r for r in residuals) / n)
    max_abs_ns = max(abs(r) for r in residuals)
    beat_period_ns = slope_ns * pulses_per_beat
    return {
        "pulses": n,
        "missed_pulses": missed,
        "slope_ns_per_pulse": slope_ns,
        "intercept_ns": intercept_ns,
        "beat_period_ns": beat_period_ns,
        "bpm": 60.0 * NS_PER_S / beat_period_ns,
        "residual_rms_ns": rms_ns,
        "residual_max_abs_ns": max_abs_ns,
        "warnings": warnings,
    }


def beat_phase(midi, clock_fit):
    starts = [event for event in midi["transport"] if event.get("kind") == "start"]
    if starts:
        phase_ns = starts[0]["epoch_ns"]
        nearest = min(midi["clock"], key=lambda event: abs(event["epoch_ns"] - phase_ns))
        return phase_ns, True, (nearest["epoch_ns"] - phase_ns) / 1e6
    return clock_fit["intercept_ns"], False, None


def midi_beats_in_window(clock_fit, phase_ns, start_ns, end_ns):
    period = clock_fit["beat_period_ns"]
    first = math.floor((start_ns - phase_ns) / period) - 1
    last = math.ceil((end_ns - phase_ns) / period) + 1
    return [phase_ns + k * period for k in range(first, last + 1) if start_ns <= phase_ns + k * period <= end_ns]


def validate_pcm_manifest(manifest, part):
    if manifest.get("v") != 2 or manifest.get("kind") != "pcm-wav":
        raise ValueError("not a v2 pcm-wav manifest")
    if manifest.get("mime") != PCM_WAV_MIME:
        raise ValueError("PCM manifest mime is not audio/wav")
    if manifest.get("source") != part["source"]:
        raise ValueError("PCM manifest source disagrees with the snapshot part")
    fmt = manifest["format"]
    if fmt["sample_rate"] < 8000 or not (1 <= fmt["channels"] <= 8) or fmt["sample_format"] not in ("i16", "f32"):
        raise ValueError("PCM format is outside the accepted limits")
    time_map = manifest["time_map"]
    if time_map["sample_rate"] != fmt["sample_rate"]:
        raise ValueError("PCM time-map rate disagrees with the format")
    if abs(time_map.get("drift_ppb", 0)) > 1_000_000:
        raise ValueError("PCM drift is outside +-1000 ppm")
    start_frame = manifest["window_start_frame"]
    end_frame = manifest["window_end_frame"]
    if manifest["frames"] != end_frame - start_frame:
        raise ValueError("PCM frames do not equal window_end_frame - window_start_frame")
    if manifest["window_start_ns"] != pcm_epoch_ns_at_frame(time_map, start_frame):
        raise ValueError("PCM window_start_ns disagrees with its time map")
    if manifest["window_end_ns"] != pcm_epoch_ns_at_frame(time_map, end_frame):
        raise ValueError("PCM window_end_ns disagrees with its time map")
    if manifest.get("anchor_epoch_ns") != time_map["anchor"]["epoch_ns"]:
        raise ValueError("PCM anchor_epoch_ns disagrees with time_map.anchor.epoch_ns")
    for field in ("gaps", "stream_gaps", "stream_lost_frames", "stream_lost_frames_estimated", "stream_loss_unknown"):
        value = manifest.get(field)
        if field == "gaps":
            if value:
                raise ValueError(f"PCM snapshot has gaps: {value}")
        elif value:
            raise ValueError(f"PCM snapshot reports loss in {field}: {value}")
    frame_period_ns = math.ceil(SCALE / pcm_rate_nano_hz(time_map))
    if abs(manifest["window_start_ns"] - part["start_epoch_ns"]) > frame_period_ns:
        raise ValueError("PCM window start differs from snapshot part by more than a frame")
    if abs(manifest["window_end_ns"] - part["end_epoch_ns"]) > frame_period_ns:
        raise ValueError("PCM window end differs from snapshot part by more than a frame")


def map_beat_this_beats(pcm_manifest, beats_result):
    time_map = pcm_manifest["time_map"]
    sample_rate = pcm_manifest["format"]["sample_rate"]
    start_frame = pcm_manifest["window_start_frame"]
    end_frame = pcm_manifest["window_end_frame"]
    file_frames = end_frame - start_frame
    mapped = []
    for seconds in beats_result.get("beats", []):
        if not isinstance(seconds, (int, float)) or not math.isfinite(seconds) or seconds < 0:
            raise ValueError(f"invalid Beat This beat time: {seconds!r}")
        frame = start_frame + int(round(seconds * sample_rate))
        clamped = frame > end_frame
        frame = min(max(frame, start_frame), end_frame)
        mapped.append({
            "file_s": float(seconds),
            "frame": frame,
            "epoch_ns": pcm_epoch_ns_at_frame(time_map, frame),
            "clamped": clamped,
        })
    if mapped and any(b["epoch_ns"] < a["epoch_ns"] for a, b in zip(mapped, mapped[1:])):
        raise ValueError("Beat This beats are not ordered in file time")
    return mapped, file_frames / sample_rate


def residual_stats(residuals_ns):
    if not residuals_ns:
        return None
    median = statistics.median(residuals_ns)
    mean_abs = sum(abs(r) for r in residuals_ns) / len(residuals_ns)
    mad = statistics.median([abs(r - median) for r in residuals_ns])
    return {
        "count": len(residuals_ns),
        "median_ns": median,
        "median_ms": median / 1e6,
        "mad_ms": mad / 1e6,
        "mean_abs_ms": mean_abs / 1e6,
        "max_abs_ms": max(abs(r) for r in residuals_ns) / 1e6,
    }


def analyze(snapshot, midi_artifact, pcm_manifest, beats_result):
    midi_part, pcm_part, part_start, part_end = unpack_snapshot(snapshot)
    events, elapsed = validate_midi_artifact(midi_artifact, midi_part)
    validate_pcm_manifest(pcm_manifest, pcm_part)
    midi = split_midi(events, elapsed)
    if not midi["clock"]:
        raise ValueError("MIDI history has no F8 clock pulses to separate from notes")
    clock_fit = fit_clock(midi["clock"])
    phase_ns, phase_anchored, start_pulse_offset_ms = beat_phase(midi, clock_fit)
    mapped_beats, file_duration_s = map_beat_this_beats(pcm_manifest, beats_result)
    overlap_start = max(part_start, pcm_manifest["window_start_ns"])
    overlap_end = min(part_end, pcm_manifest["window_end_ns"])
    if overlap_start >= overlap_end:
        raise ValueError("no common window between MIDI and PCM")
    midi_grid = midi_beats_in_window(clock_fit, phase_ns, overlap_start, overlap_end)
    if not midi_grid:
        raise ValueError("no MIDI clock beats in the common window")

    beats_in_overlap = [b for b in mapped_beats if overlap_start <= b["epoch_ns"] <= overlap_end]
    beat_residuals = []
    for beat in beats_in_overlap:
        nearest = min(midi_grid, key=lambda t: abs(t - beat["epoch_ns"]))
        beat_residuals.append(beat["epoch_ns"] - nearest)
    beat_epochs = [b["epoch_ns"] for b in beats_in_overlap]
    beat_intervals = [b - a for a, b in zip(beat_epochs, beat_epochs[1:])]
    bt_median_interval = statistics.median(beat_intervals) if beat_intervals else None
    bt_bpm = 60.0 * NS_PER_S / bt_median_interval if bt_median_interval else None

    note_clock_residuals = []
    note_bt_residuals = []
    for note in midi["note_onsets"]:
        if not (overlap_start <= note["epoch_ns"] <= overlap_end):
            continue
        nearest_clock = min(midi_grid, key=lambda t: abs(t - note["epoch_ns"]))
        note_clock_residuals.append(note["epoch_ns"] - nearest_clock)
        if beats_in_overlap:
            nearest_bt = min(beats_in_overlap, key=lambda b: abs(b["epoch_ns"] - note["epoch_ns"]))
            note_bt_residuals.append(note["epoch_ns"] - nearest_bt["epoch_ns"])

    naive_vs_drift = []
    for beat in mapped_beats:
        naive = pcm_manifest["window_start_ns"] + round(beat["file_s"] * NS_PER_S)
        naive_vs_drift.append(beat["epoch_ns"] - naive)

    return {
        "window": {
            "snapshot_part_s": (part_end - part_start) / NS_PER_S,
            "overlap_s": (overlap_end - overlap_start) / NS_PER_S,
            "overlap_start_ns": overlap_start,
            "overlap_end_ns": overlap_end,
        },
        "midi": {
            "events": len(events),
            "clock_pulses": len(midi["clock"]),
            "transport": len(midi["transport"]),
            "note_onsets": len(midi["note_onsets"]),
            "note_offs": len(midi["note_offs"]),
            "cc": len(midi["cc"]),
            "other": len(midi["other"]),
            "malformed": len(midi["malformed"]),
            "channels": sorted({n["channel"] for n in midi["note_onsets"]}),
            "clock_fit": clock_fit,
            "phase_anchored": phase_anchored,
            "start_to_nearest_pulse_ms": start_pulse_offset_ms,
            "clock_snapshot": midi_artifact.get("clock"),
        },
        "pcm": {
            "format": pcm_manifest["format"],
            "frames": pcm_manifest["frames"],
            "duration_s": pcm_manifest["frames"] / pcm_manifest["format"]["sample_rate"],
            "window_start_ns": pcm_manifest["window_start_ns"],
            "window_end_ns": pcm_manifest["window_end_ns"],
            "drift_ppb": pcm_manifest["time_map"].get("drift_ppb", 0),
            "clock_snapshot": pcm_manifest.get("clock"),
        },
        "beats": {
            "model": beats_result.get("model"),
            "file_beats": len(beats_result.get("beats", [])),
            "file_downbeats": len(beats_result.get("downbeats", [])),
            "file_duration_s": file_duration_s,
            "mapped_in_overlap": len(beats_in_overlap),
            "beat_bpm": bt_bpm,
            "clock_bpm": clock_fit["bpm"],
            "residual_to_midi_clock": residual_stats(beat_residuals),
            "max_naive_minus_drift_map_ms": max((abs(d) for d in naive_vs_drift), default=0) / 1e6,
        },
        "notes": {
            "residual_to_midi_clock": residual_stats(note_clock_residuals),
            "residual_to_beat_this": residual_stats(note_bt_residuals),
        },
    }


def build_fixture():
    node = "audio/rack.example"
    midi_source = "24:0"
    pcm_source = "pcm:rack:0"
    midi_generation = "11111111-1111-4111-8111-111111111111"
    pcm_generation = "22222222-2222-4222-8222-222222222222"
    request_id = "33333333-3333-4333-8333-333333333333"
    window_start = 1_700_000_000_000_000_000
    duration_ns = 20 * NS_PER_S
    window_end = window_start + duration_ns
    clock_snapshot = {
        "offset_ns": -1_250_000_000,
        "uncertainty_ns": 2_000_000,
        "samples": 8,
        "dialed_in": True,
        "sampled_at_epoch_ns": window_start - 30 * NS_PER_S,
    }

    sample_rate = 48_000
    channels = 2
    drift_ppb = 25_000
    time_map = {
        "sample_rate": sample_rate,
        "anchor": {"frame": 4_800_000, "epoch_ns": window_start},
        "drift_ppb": drift_ppb,
    }
    frames = duration_ns * pcm_rate_nano_hz(time_map) // SCALE
    start_frame = time_map["anchor"]["frame"]
    end_frame = start_frame + frames
    pcm_window_end = pcm_epoch_ns_at_frame(time_map, end_frame)
    if pcm_window_end != window_end:
        raise AssertionError(f"fixture PCM end {pcm_window_end} != {window_end}")
    pcm_manifest = {
        "v": 2,
        "kind": "pcm-wav",
        "mime": PCM_WAV_MIME,
        "request_id": request_id,
        "node": node,
        "instance": "instance-1",
        "source": pcm_source,
        "generation": pcm_generation,
        "format": {"sample_rate": sample_rate, "channels": channels, "sample_format": "f32"},
        "requested_seconds": 20,
        "window_start_frame": start_frame,
        "window_end_frame": end_frame,
        "frames": frames,
        "window_start_ns": window_start,
        "window_end_ns": pcm_window_end,
        "anchor_epoch_ns": time_map["anchor"]["epoch_ns"],
        "time_map": time_map,
        "clock": clock_snapshot,
        "gaps": [],
        "stream_gaps": 0,
        "stream_lost_frames": 0,
        "stream_lost_frames_estimated": 0,
        "stream_loss_unknown": 0,
    }

    bpm = 120.0
    pulse_period_num = 60 * NS_PER_S
    start_time = window_start + 250_000_000
    raw_events = []

    def add_event(epoch_ns, payload):
        raw_events.append((int(epoch_ns), len(raw_events), list(payload)))

    add_event(start_time, [0xFA])  # Start defines beat 0; clock pulses follow.
    pulse_index = 1
    while True:
        t = start_time + round(pulse_index * pulse_period_num / (bpm * PULSES_PER_BEAT))
        if t >= window_end - 100_000_000:
            break
        add_event(t, [0xF8])
        pulse_index += 1

    beat_times = []
    for k in range(1, 39):
        beat_time = start_time + round(k * 60 * NS_PER_S / bpm)
        if beat_time >= window_end - 400_000_000:
            break
        beat_times.append(beat_time)
    for k, beat_time in enumerate(beat_times[:16]):
        channel = 11 if k % 2 == 0 else 12
        status_on = 0x90 | (channel - 1)
        status_off = 0x80 | (channel - 1)
        onset = beat_time + 4_000_000
        add_event(onset, [status_on, 48 + (k % 8), 96])
        add_event(onset + 180_000_000, [status_off, 48 + (k % 8), 0])
    add_event(start_time + 3_100_000_000, [0xB1, 1, 64])
    add_event(start_time + 5_500_000_000, [0xE2, 0x00, 0x40])

    ordered = sorted(raw_events, key=lambda item: (item[0], item[1]))
    base_elapsed = 100 * NS_PER_S
    events = [{"epoch_ns": epoch, "source": midi_source, "bytes": payload}
              for epoch, _, payload in ordered]
    elapsed = [base_elapsed + (epoch - window_start) for epoch, _, _ in ordered]
    midi_artifact = {
        "v": 1,
        "kind": "midi-history",
        "request_id": request_id,
        "node": node,
        "instance": "instance-1",
        "window_end_ns": window_end,
        "window_start_ns": window_start,
        "clock": clock_snapshot,
        "window": {
            "source": midi_source,
            "generation": midi_generation,
            "seconds": 20.0,
            "start_position": 100,
            "end_position": 100 + len(events),
            "start_elapsed_ns": base_elapsed,
            "end_elapsed_ns": base_elapsed + duration_ns,
            "wallclock_anchor": {"elapsed_ns": elapsed[-1], "epoch_ns": ordered[-1][0]},
            "event_elapsed_ns": elapsed,
            "events": events,
        },
    }

    # Independent beat detector result: 12 ms late against the MIDI clock,
    # one interior beat missed, and expressed relative to the extracted WAV.
    latency_ns = 12_000_000
    beat_this_beats = []
    beat_this_downbeats = []
    for k, beat_time in enumerate(beat_times):
        if k == 14:
            continue
        audio_epoch = beat_time + latency_ns
        frame = nearest_frame_for_epoch(time_map, audio_epoch)
        seconds = (frame - start_frame) / sample_rate
        beat_this_beats.append(seconds)
        if k % 4 == 0:
            beat_this_downbeats.append(seconds)
    beats_result = {
        "file": "synthetic-pcm.wav",
        "model": "synthetic-beat-this",
        "bpm": bpm,
        "beats": beat_this_beats,
        "downbeats": beat_this_downbeats,
    }

    snapshot = {
        "v": 1,
        "kind": "audio-snapshot",
        "requested_at_epoch_ns": window_end + 2 * NS_PER_S,
        "requested_by": "principal-synthetic",
        "performer": "actor-synthetic",
        "start_epoch_ns": window_start,
        "end_epoch_ns": window_end,
        "kept_start_epoch_ns": window_start,
        "kept_end_epoch_ns": window_end,
        "parts": [
            {
                "node": node,
                "source": midi_source,
                "label": "KeyStep Pro",
                "generation": midi_generation,
                "start_epoch_ns": window_start,
                "end_epoch_ns": window_end,
                "hash": "a" * 32,
                "mime": MIDI_HISTORY_MIME,
                "bytes": 1234,
            },
            {
                "node": node,
                "source": pcm_source,
                "label": pcm_source,
                "generation": pcm_generation,
                "start_epoch_ns": window_start,
                "end_epoch_ns": window_end,
                "hash": "b" * 32,
                "mime": PCM_WAV_MIME,
                "bytes": 7_680_000,
            },
        ],
        "pending": [],
        "skipped": [],
        "manifest": "c" * 32,
        "block": "synthetic#1",
    }
    return snapshot, midi_artifact, pcm_manifest, beats_result


def self_check(report):
    midi = report["midi"]
    pcm = report["pcm"]
    beats = report["beats"]
    notes = report["notes"]
    fit = midi["clock_fit"]

    assert midi["clock_pulses"] > 900, midi["clock_pulses"]
    assert midi["note_onsets"] == 16, midi["note_onsets"]
    assert midi["channels"] == [11, 12], midi["channels"]
    assert midi["transport"] == 1 and midi["malformed"] == 0
    assert midi["phase_anchored"] is True
    assert abs(fit["bpm"] - 120.0) < 0.001, fit["bpm"]
    assert fit["missed_pulses"] == 0, fit["missed_pulses"]
    assert fit["residual_rms_ns"] < 100.0, fit["residual_rms_ns"]
    assert fit["warnings"] == [], fit["warnings"]
    assert pcm["format"] == {"sample_rate": 48000, "channels": 2, "sample_format": "f32"}
    assert pcm["drift_ppb"] == 25_000
    assert pcm["frames"] == 960_024, pcm["frames"]
    beat_res = beats["residual_to_midi_clock"]
    assert beats["mapped_in_overlap"] == 37, beats["mapped_in_overlap"]
    assert beat_res and abs(beat_res["median_ms"] - 12.0) < 0.025, beat_res
    assert beats["beat_bpm"] is not None and abs(beats["beat_bpm"] - 120.0) < 0.01, beats["beat_bpm"]
    assert beats["max_naive_minus_drift_map_ms"] > 0.4, beats["max_naive_minus_drift_map_ms"]
    note_clock = notes["residual_to_midi_clock"]
    note_bt = notes["residual_to_beat_this"]
    assert note_clock and abs(note_clock["median_ms"] - 4.0) < 0.025, note_clock
    assert note_bt and abs(note_bt["median_ms"] - (-8.0)) < 0.05, note_bt


def emit(directory, snapshot, midi_artifact, pcm_manifest, beats_result, report):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    objects = {
        "snapshot.json": snapshot,
        "midi-history.json": midi_artifact,
        "pcm-manifest.json": pcm_manifest,
        "beat-this.json": beats_result,
        "report.json": report,
    }
    for name, value in objects.items():
        (directory / name).write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--emit", metavar="DIR", help="also write synthetic JSON fixtures and report here")
    args = parser.parse_args()
    snapshot, midi_artifact, pcm_manifest, beats_result = build_fixture()
    report = analyze(snapshot, midi_artifact, pcm_manifest, beats_result)
    self_check(report)
    if args.emit:
        emit(args.emit, snapshot, midi_artifact, pcm_manifest, beats_result, report)
    beats = report["beats"]
    midi = report["midi"]
    notes = report["notes"]
    print(f"window: {report['window']['overlap_s']:.3f} s overlap, "
          f"midi clock {midi['clock_pulses']} pulses, {midi['note_onsets']} note onsets, "
          f"{midi['transport']} transport")
    print(f"clock: {midi['clock_fit']['bpm']:.6f} BPM, "
          f"rms {midi['clock_fit']['residual_rms_ns']:.3f} ns, "
          f"missed {midi['clock_fit']['missed_pulses']}")
    print(f"pcm: {report['pcm']['frames']} frames at {report['pcm']['format']['sample_rate']} Hz, "
          f"{report['pcm']['drift_ppb']} ppb drift, "
          f"naive-vs-drift map max {beats['max_naive_minus_drift_map_ms']:.3f} ms")
    print(f"beats: {beats['mapped_in_overlap']} mapped in overlap, "
          f"bpm {beats['beat_bpm']:.3f}, residual to MIDI clock "
          f"median {beats['residual_to_midi_clock']['median_ms']:.3f} ms")
    print(f"notes: residual to MIDI clock median {notes['residual_to_midi_clock']['median_ms']:.3f} ms, "
          f"to Beat This median {notes['residual_to_beat_this']['median_ms']:.3f} ms")
    print("rehearsal OK")


if __name__ == "__main__":
    main()
