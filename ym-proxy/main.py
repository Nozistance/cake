"""Yandex Music bridge for cake. Runs on a Russian IP; the bot calls it with a shared secret."""
import logging
import os
import secrets

from fastapi import FastAPI, Header, HTTPException
from fastapi.responses import Response
from pydantic import BaseModel
from yandex_music import Client

from matching import pick

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
log = logging.getLogger("ym-proxy")

SECRET = os.environ["YM_SECRET"]
# Fails at startup on a bad token rather than on every request.
client = Client(os.environ["YM_TOKEN"]).init()

app = FastAPI()


class TrackRequest(BaseModel):
    title: str
    artist: str = ""
    duration_s: int | None = None


class IdRequest(BaseModel):
    id: str


def check(x_secret: str | None) -> None:
    if not x_secret or not secrets.compare_digest(x_secret, SECRET):
        raise HTTPException(status_code=401, detail="bad secret")


def cover(uri: str | None) -> str | None:
    return "https://" + uri.replace("%%", "400x400") if uri else None


def song(t, disc=1, pos=1, cover_url=None) -> dict:
    return {
        "id": str(t.id),
        "title": t.title or "",
        "artist": ", ".join(a.name for a in (t.artists or [])),
        "duration_s": (t.duration_ms or 0) // 1000,
        "disc": disc,
        "track": pos,
        "cover_url": cover_url or cover(t.cover_uri),
    }


def mp3(track_id) -> bytes:
    infos = client.tracks_download_info(track_id, get_direct_links=True)
    mp3s = [i for i in infos if i.codec == "mp3"]
    if not mp3s:
        raise HTTPException(status_code=502, detail="no mp3")
    best = max(mp3s, key=lambda i: i.bitrate_in_kbps)
    if best.preview:
        raise HTTPException(status_code=502, detail="preview only (no Plus?)")
    return best.download_bytes()


@app.get("/health")
def health():
    return {"ok": True}


@app.post("/track")
def track(req: TrackRequest, x_secret: str | None = Header(None)):
    """Resolve a Spotify track by metadata, then return its MP3."""
    check(x_secret)
    query = f"{req.artist} {req.title}".strip()
    result = client.search(query, type_="track", nocorrect=True)
    tracks = result.tracks.results if result and result.tracks else []
    found = pick(tracks, req.duration_s, req.artist)
    if found is None:
        log.warning("no match: %r duration=%s", query, req.duration_s)
        raise HTTPException(status_code=404, detail="no match")
    artist = found.artists[0].name if found.artists else ""
    log.info(
        "match %r -> %s %r / %r %.1fs",
        query, found.id, artist, found.title, (found.duration_ms or 0) / 1000,
    )
    data = mp3(found.id)
    log.info("sent %s at %d bytes", found.id, len(data))
    return Response(content=data, media_type="audio/mpeg")


@app.post("/yandex/track")
def yandex_track(req: IdRequest, x_secret: str | None = Header(None)):
    check(x_secret)
    tracks = client.tracks([req.id])
    t = tracks[0] if tracks else None
    if not t or not t.available:
        raise HTTPException(status_code=404, detail="not found")
    return {"songs": [song(t)]}


@app.post("/yandex/album")
def yandex_album(req: IdRequest, x_secret: str | None = Header(None)):
    check(x_secret)
    album = client.albums_with_tracks(req.id)
    if not album:
        raise HTTPException(status_code=404, detail="not found")
    cover_url = cover(album.cover_uri)
    songs = [
        song(t, disc, pos, cover_url)
        for disc, volume in enumerate(album.volumes or [], 1)
        for pos, t in enumerate(volume, 1)
        if t.available
    ]
    if not songs:
        raise HTTPException(status_code=404, detail="nothing available")
    return {
        "title": album.title or "",
        "artist": ", ".join(a.name for a in (album.artists or [])),
        "year": album.year,
        "songs": songs,
    }


@app.post("/yandex/audio")
def yandex_audio(req: IdRequest, x_secret: str | None = Header(None)):
    check(x_secret)
    data = mp3(req.id)
    log.info("sent yandex %s at %d bytes", req.id, len(data))
    return Response(content=data, media_type="audio/mpeg")
