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
from staticdb import Database, Files

# More than fits in one buffer of a stream.
LARGE = random.Random(1).randbytes(3_000_001)


@pytest.fixture
def photos(db: Database) -> Files:
    return db.files("photos", partition_key="user", id="name")


class Untouched(io.BytesIO):
    """Nobody may read this."""

    def read(self, size: int | None = -1) -> bytes:
        raise AssertionError("it was read")


class Broken(io.BytesIO):
    def read(self, size: int | None = -1) -> bytes:
        if self.tell() > 1_000_000:
            raise ConnectionResetError("the client is gone")
        return super().read(size)


def test_files_come_back_as_they_were(photos: Files) -> None:
    where: Any
    for number, data in enumerate((b"", b"\x89PNG", LARGE)):
        where = {"user": "user1", "name": f"{number}.jpg"}
        for file in (data, io.BytesIO(data)):
            for size in (None, len(data)):
                if isinstance(file, io.BytesIO):
                    file.seek(0)
                photos.insert(file, **where, size=size)
                assert photos.get(**where) == data
                assert [*photos.list(user="user1")] == [{**where, "size": len(data)}]
                stream = photos.get_stream(**where)
                assert stream
                with stream:
                    assert stream.read() == data
                photos.put(b"other", **where)
                if isinstance(file, io.BytesIO):
                    file.seek(0)
                photos.put(file, **where, size=size)
                assert photos.get(**where) == data
                assert photos.delete(**where) and not photos.delete(**where)
                assert photos.get(**where) is None and photos.get_stream(**where) is None


def test_a_file_is_inserted_only_once(photos: Files, db: Database) -> None:
    photos.insert(b"old", user="user1", name="a")
    for data in (b"new", LARGE, Untouched(LARGE)):
        with pytest.raises(staticdb.ExistsError, match="there is one with the same keys already"):
            photos.insert(data, user="user1", name="a")

    class Slow(io.BytesIO):
        """Somebody else is faster while it is read."""

        def read(self, size: int | None = -1) -> bytes:
            photos.put(b"faster", user="user1", name="b")
            return super().read(size)

    with pytest.raises(staticdb.ExistsError):
        photos.insert(Slow(LARGE), user="user1", name="b")
    assert photos.get(user="user1", name="a") == b"old" and photos.get(user="user1", name="b") == b"faster"
    assert db.stores()[0].large_values == 0
    photos.put(Slow(LARGE), user="user1", name="b")
    assert photos.get(user="user1", name="b") == LARGE


def test_a_stream_is_like_any_other_file(db: Database, tmp_path: Path) -> None:
    videos = db.files("videos", id="name")
    (tmp_path / "in").write_bytes(LARGE)
    with open(tmp_path / "in", "rb") as file:
        videos.insert(file, name="beach.mp4")
    stream = videos.get_stream(name="beach.mp4")
    assert stream
    # It stays the same, whatever happens meanwhile.
    videos.put(b"new", name="beach.mp4")
    with stream, open(tmp_path / "out", "wb") as output:
        assert stream.read(10) == LARGE[:10]
        assert stream.read(1_000_000) == LARGE[10:1_000_010]
        shutil.copyfileobj(stream, output)
        assert stream.read(1) == b""
    assert (tmp_path / "out").read_bytes() == LARGE[1_000_010:]
    with pytest.raises(ValueError, match="closed"):
        stream.read(1)
    assert videos.get(name="beach.mp4") == b"new"


def test_a_stream_says_why_it_cannot_go_on(tmp_path: Path) -> None:
    with staticdb.open(tmp_path / "db") as db:
        videos = db.files("videos", id="name")
        videos.put(LARGE, name="beach.mp4")
        stream = videos.get_stream(name="beach.mp4")
        assert stream
    with stream, pytest.raises(staticdb.UnavailableError):
        stream.read()

    pages = tmp_path / "db" / "pages.dat"
    good = pages.read_bytes()
    bad = good.replace(LARGE[2_000_000:2_000_010], bytes(10))
    assert bad != good
    pages.write_bytes(bad)
    with staticdb.open(tmp_path / "db") as db:
        stream = db.files("videos", id="name").get_stream(name="beach.mp4")
        assert stream
        with stream:
            assert stream.read(1_000_000) == LARGE[:1_000_000]
            with pytest.raises(staticdb.DamagedError, match="pages.dat is damaged"):
                stream.read()


def test_nobody_sees_a_file_before_the_end(db: Database) -> None:
    videos = db.files("videos", id="name")
    for data in (b"small", LARGE):
        for size in (None, len(data)):
            with db.transaction() as t:
                t.insert(videos, io.BytesIO(data), name="beach.mp4", size=size)
                assert videos.get(name="beach.mp4") is None and [*videos.list()] == []
            assert videos.get(name="beach.mp4") == data
            assert videos.delete(name="beach.mp4")


def test_a_file_that_fails_leaves_nothing_behind(db: Database) -> None:
    class TooMuch(io.BytesIO):
        def read(self, size: int | None = -1) -> bytes:
            return super().read()

    videos = db.files("videos", id="name")
    videos.put(b"old", name="beach.mp4")
    for save, name in ((videos.put, "beach.mp4"), (videos.insert, "new.mp4")):
        with pytest.raises(ConnectionResetError, match="the client is gone"):
            save(Broken(LARGE), name=name)
        text: Any = io.StringIO("text")
        with pytest.raises(TypeError, match="binary mode"):
            save(text, name=name)
        path: Any = "beach.mp4"
        with pytest.raises(AttributeError, match="read"):
            save(path, name=name)
        with pytest.raises(ValueError, match="more than was asked for"):
            save(TooMuch(LARGE), name=name)
        for data in (b"small", LARGE):
            for size in (len(data) - 1, len(data) + 1):
                for file in (data, io.BytesIO(data)):
                    with pytest.raises(staticdb.InvalidError, match="size"):
                        save(file, name=name, size=size)
    assert [*videos.list()] == [{"name": "beach.mp4", "size": 3}] and videos.get(name="beach.mp4") == b"old"
    assert db.stores()[0].large_values == 0


def test_large_files_are_listed_with_their_size(photos: Files) -> None:
    sizes = {"a": 0, "b": 1, "c": 300_000, "d": len(LARGE)}
    for name, size in sizes.items():
        photos.insert(LARGE[:size], user="user1", name=name)
    expected = [{"user": "user1", "name": name, "size": size} for name, size in sizes.items()]
    assert [*photos.list(user="user1")] == [*photos.list()] == expected
    assert [*photos.list(user="user2")] == []


def test_waiting_can_be_interrupted(tmp_path: Path) -> None:
    """With hardly any memory for streams, the second one waits for the first. Ctrl+C ends that, and other
    threads go on meanwhile."""
    with staticdb.open(tmp_path / "db", stream_memory=0) as db:
        videos = db.files("videos", id="name")
        videos.put(LARGE, name="beach.mp4")
        first = videos.get_stream(name="beach.mp4")
        assert first
        timer = threading.Timer(0.3, _thread.interrupt_main)
        timer.start()
        with pytest.raises(KeyboardInterrupt):
            videos.get_stream(name="beach.mp4")
        timer.join()
        # The same in a transaction. Nothing of it is saved.
        timer = threading.Timer(0.3, _thread.interrupt_main)
        timer.start()
        with pytest.raises(KeyboardInterrupt), db.transaction() as t:
            t.put(videos, io.BytesIO(LARGE), name="beach.mp4")
        timer.join()
        first.close()
        second = videos.get_stream(name="beach.mp4")
        assert second
        with second:
            assert second.read() == LARGE
