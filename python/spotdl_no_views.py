#!/opt/spotdl/bin/python3
"""Run spotdl with the expensive checks off.

- View counting: spotdl calls yt-dlp once per search candidate just to read its
  view count (~2 s each, up to 16 calls and ~33 s on a single track) and only
  uses it to break ties within 8 match points. With every count at 0,
  get_best_result falls back to the highest match score.
- In `url` mode the matched link is already a playable YouTube URL, so the extra
  yt-dlp extraction done only to canonicalize it to `original_url` is skipped.
- The startup preflight search ("a") only logs a warning when it fails.
"""

import sys

from spotdl.providers.audio.base import AudioProvider


def _best_result(self, results):
    # spotdl's get_best_result leaves its loop variable pointing at the last
    # candidate scored within 8 points of the best; when every view count is 0
    # it returns exactly that one - the worst match in the band. With views off,
    # the score alone decides, and it is also the score checked against 80.
    return max(results.items(), key=lambda item: item[1])


AudioProvider.get_best_result = _best_result

if "url" in sys.argv:
    _original = AudioProvider.get_download_metadata

    def _fast(self, url, download=False):
        if not download:
            return {"original_url": url}
        return _original(self, url, download)

    AudioProvider.get_download_metadata = _fast

import spotdl.console.entry_point as entry  # noqa: E402

entry.check_ytmusic_connection = lambda: True  # noqa: E731

from spotdl.console import console_entry_point  # noqa: E402

if __name__ == "__main__":
    console_entry_point()
