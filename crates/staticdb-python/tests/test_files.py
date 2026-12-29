"""Photos and other files, and streams."""

import _thread
import io
import random
import shutil
import threading
from pathlib import Path
from typing import Any

import pytest

import staticdb
from staticdb import Changes, Database

# More than fits in one buffer of a stream.
LARGE = random.Random(1).randbytes(3_000_001)


def test_files_come_back_as_they_were(db: Database) -> None:
    photos = db.create_files("photos", partition_key=True)
    assert photos.has_partition_key and not db.create_files("others").has_partition_key
    for number, data in enumerate((b"", b"\x89PNG", LARGE)):
        address = ("user1", f"{number}.jpg")
        photos.put(address, data)
        assert photos.get(address) == data
        photos.put(address, io.BytesIO(data))
        assert photos.get(address) == data
        stream = photos.get_stream(address)
        assert stream
        with stream:
            assert stream.read() == data
        photos.delete(address)
        assert photos.get(address) is None and photos.get_stream(address) is None


def test_a_stream_is_like_any_other_file(db: Database, tmp_path: Path) -> None:
    videos = db.create_files("videos")
    (tmp_path / "in").write_bytes(LARGE)
    with open(tmp_path / "in", "rb") as file:
        videos.put("beach.mp4", file)
    stream = videos.get_stream("beach.mp4")
    assert stream
    # It stays the same, whatever happens meanwhile.
    videos.put("beach.mp4", b"new")
    with stream, open(tmp_path / "out", "wb") as output:
        assert stream.read(10) == LARGE[:10]
        assert stream.read(1_000_000) == LARGE[10:1_000_010]
        shutil.copyfileobj(stream, output)
        assert stream.read(1) == b""
    assert (tmp_path / "out").read_bytes() == LARGE[1_000_010:]
    with pytest.raises(ValueError, match="closed"):
        stream.read(1)
    assert videos.get("beach.mp4") == b"new"


def test_nobody_sees_an_upload_before_the_commit(db: Database) -> None:
    videos = db.create_files("videos")
    for data in (b"small", LARGE):
        upload = videos.upload("beach.mp4", io.BytesIO(data), len(data))
        assert videos.get("beach.mp4") is None
        changes = Changes()
        changes.set(videos, "beach.mp4", upload)
        db.commit(changes)
        assert videos.get("beach.mp4") == data
        with pytest.raises(staticdb.InvalidError, match="used before"):
            changes.set(videos, "beach.mp4", upload)
        videos.delete("beach.mp4")


def test_an_upload_that_fails_leaves_nothing_behind(db: Database) -> None:
    class Broken(io.BytesIO):
        def read(self, size: int | None = -1) -> bytes:
            if self.tell() > 1_000_000:
                raise ConnectionResetError("the client is gone")
            return super().read(size)

    class TooMuch(io.BytesIO):
        def read(self, size: int | None = -1) -> bytes:
            return super().read()

    videos = db.create_files("videos")
    videos.put("beach.mp4", b"old")
    with pytest.raises(ConnectionResetError, match="the client is gone"):
        videos.put("beach.mp4", Broken(LARGE))
    text: Any = io.StringIO("text")
    with pytest.raises(TypeError, match="binary mode"):
        videos.put("beach.mp4", text)
    with pytest.raises(ValueError, match="more than was asked for"):
        videos.put("beach.mp4", TooMuch(LARGE))
    for size in (len(LARGE) - 1, len(LARGE) + 1):
        with pytest.raises(staticdb.InvalidError):
            videos.upload("beach.mp4", io.BytesIO(LARGE), size)
    assert videos.get("beach.mp4") == b"old"
    assert db.stores()[0].large_values == 0


def test_waiting_can_be_interrupted(tmp_path: Path) -> None:
    """With hardly any memory for streams, the second one waits for the first. Ctrl+C ends that, and other
    threads go on meanwhile."""
    with staticdb.open(tmp_path / "db", stream_memory=0) as db:
        videos = db.create_files("videos")
        videos.put("beach.mp4", LARGE)
        first = videos.get_stream("beach.mp4")
        assert first
        timer = threading.Timer(0.3, _thread.interrupt_main)
        timer.start()
        with pytest.raises(KeyboardInterrupt):
            videos.get_stream("beach.mp4")
        timer.join()
        first.close()
        second = videos.get_stream("beach.mp4")
        assert second
        with second:
            assert second.read() == LARGE
