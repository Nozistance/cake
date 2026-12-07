"""Track matching, kept separate so it can be tested without the network client."""
import os
import re

# Spotify and Yandex often disagree by a few seconds; see test_matching.py.
TOLERANCE_S = int(os.environ.get("YM_MATCH_TOLERANCE_S", "10"))


def _norm(s):
    return " ".join(p for p in re.split(r"\W+", s.lower()) if p)


def _artist_parts(s):
    # "Daft Punk, Pharrell Williams" / "A feat. B" → separate names to look for.
    parts = re.split(r",|&|\bfeat\.?\b|\bft\.?\b|\bvs\.?\b", s.lower())
    return [p for p in map(_norm, parts) if p]


def _artist_ok(song_artist, yt_artists):
    names = [_norm(a.name) for a in yt_artists or []]
    return not song_artist or any(
        part in name or name in part
        for part in _artist_parts(song_artist)
        for name in names
    )


def pick(tracks, duration_s, song_artist="", tolerance_s=TOLERANCE_S):
    """First available track by the same artist whose duration fits, else None."""
    for t in tracks:
        if not t.available:
            continue
        if duration_s is not None and abs((t.duration_ms or 0) / 1000 - duration_s) > tolerance_s:
            continue
        if not _artist_ok(song_artist, t.artists):
            continue
        return t
    return None
