#!/opt/spotdl/bin/python3
"""Run spotdl with view counting off.

spotdl calls yt-dlp once per search candidate just to read its view count
(~2 s each, up to 16 calls and ~33 s on a single track), and only uses the
number to break ties between candidates within 8 match points. With every
view count at 0, get_best_result falls back to the highest match score.
"""

from spotdl.providers.audio.base import AudioProvider

AudioProvider.get_views = lambda self, url: 0  # noqa: ARG005

from spotdl.console import console_entry_point  # noqa: E402

if __name__ == "__main__":
    console_entry_point()
