"""Yandex Music bridge for cake. Runs on a Russian IP; the bot calls POST /track."""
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


def check(x_secret: str | None) -> None:
    if not x_secret or not secrets.compare_digest(x_secret, SECRET):
        raise HTTPException(status_code=401, detail="bad secret")


@app.get("/health")
def health():
    return {"ok": True}


@app.post("/track")
def track(req: TrackRequest, x_secret: str | None = Header(None)):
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

    infos = client.tracks_download_info(found.id, get_direct_links=True)
    mp3 = [i for i in infos if i.codec == "mp3"]
    if not mp3:
        raise HTTPException(status_code=502, detail="no mp3")
    best = max(mp3, key=lambda i: i.bitrate_in_kbps)
    if best.preview:
        raise HTTPException(status_code=502, detail="preview only (no Plus?)")
    data = best.download_bytes()
    log.info("sent %s at %d kbps, %d bytes", found.id, best.bitrate_in_kbps, len(data))
    return Response(content=data, media_type="audio/mpeg")
