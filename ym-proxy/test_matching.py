import types
import unittest

from matching import pick


def artist(name):
    return types.SimpleNamespace(name=name)


def track(tid, duration_s, available=True, artists=("Artist",)):
    return types.SimpleNamespace(
        id=tid,
        duration_ms=duration_s * 1000,
        available=available,
        artists=[artist(a) for a in artists],
    )


class PickTest(unittest.TestCase):
    def test_skips_unavailable(self):
        found = pick([track(1, 100, available=False), track(2, 100)], 100, "Artist")
        self.assertEqual(found.id, 2)

    def test_duration_tolerance(self):
        # Spotify 326 s vs Yandex 320 s is 6 s apart: rejected at 5, accepted at 10.
        one = [track(1, 320)]
        self.assertIsNone(pick(one, 326, "Artist", tolerance_s=5))
        self.assertEqual(pick(one, 326, "Artist", tolerance_s=10).id, 1)

    def test_no_duration_takes_first_available(self):
        self.assertEqual(pick([track(1, 10), track(2, 900)], None, "Artist").id, 1)

    def test_rejects_cover_by_artist(self):
        tracks = [track(1, 369, artists=("Funk Punk",)), track(2, 369, artists=("Daft Punk",))]
        self.assertEqual(pick(tracks, 369, "Daft Punk").id, 2)

    def test_multi_artist_matches_either_name(self):
        tracks = [track(1, 200, artists=("Pharrell Williams",))]
        self.assertEqual(pick(tracks, 200, "Daft Punk, Pharrell Williams").id, 1)

    def test_no_artist_disables_filter(self):
        self.assertEqual(pick([track(1, 100, artists=("Anyone",))], 100, "").id, 1)

    def test_empty(self):
        self.assertIsNone(pick([], 100, "Artist"))


if __name__ == "__main__":
    unittest.main()
