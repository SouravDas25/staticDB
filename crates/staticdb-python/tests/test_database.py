"""The database itself: folders, collections, closing, and programs that are killed."""

import os
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import pytest
from conftest import Order

import staticdb
from staticdb import Database, Folder


def test_a_database_can_be_opened_again(tmp_path: Path) -> None:
    # Each gets a share that fits its limit, so both get about the same.
    folders = [Folder(tmp_path / name, limit=5 << 30) for name in ("one", "two")]
    all = [Order(f"user{number}", "order", number) for number in range(50)]
    with staticdb.open(*folders, cache_memory=0) as db:
        orders = db.create_collection("orders", Order)
        for order in all:
            orders.put(order)
        first, second = db.stores()
        assert (first.store, second.store, first.limit) == (1, 2, 5 << 30)
        assert first.saves + second.saves >= 50 and first.saves and second.saves
        assert first.fill == "normal" and not first.is_stopped and first.save_time.total_seconds() > 0
        with pytest.raises(staticdb.LockedError):
            staticdb.open(*folders)
        db.set_limit(1, 6 << 30)
        assert db.stores()[0].limit == 6 << 30
        with pytest.raises(staticdb.InvalidError):
            db.set_limit(3, 6 << 30)
        db.compact()

    with staticdb.open(*reversed(folders)) as db:
        found = db.collection("orders", Order)
        assert found and [found.get((order.user, order.id)) for order in all] == all
        assert db.missing() == []
    with pytest.raises(staticdb.MissingError):
        staticdb.open(folders[0])
    with staticdb.open(folders[0], without_missing=True) as db:
        assert db.missing() == [2]
        found = db.collection("orders", Order)
        assert found
        results = []
        for order in all:
            try:
                results.append(found.get((order.user, order.id)) == order)
            except staticdb.UnavailableError:
                results.append(False)
        assert True in results and False in results


def test_what_cannot_be_opened(tmp_path: Path) -> None:
    (tmp_path / "file").write_text("no folder")
    with pytest.raises(staticdb.IoError):
        staticdb.open(tmp_path / "file")
    with pytest.raises(staticdb.InvalidError):
        staticdb.open()
    with pytest.raises(staticdb.InvalidError):
        staticdb.open(Folder(tmp_path / "db", limit=1000))
    with staticdb.open(tmp_path / "db", largest_value=1000) as db:
        with pytest.raises(staticdb.TooLargeError):
            db.create_files("photos").put("a", bytes(1001))


def test_collections_can_be_created_and_deleted(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    photos = db.create_files("photos")
    assert db.names() == ["orders", "photos"]
    assert db.collection("orders", Order) and db.files("photos")
    assert db.collection("photos", Order) is None and db.collection("none", Order) is None
    assert db.files("none") is None
    with pytest.raises(staticdb.InvalidError):
        db.create_files("orders")
    with pytest.raises(staticdb.InvalidError):
        db.create_files("")
    photos.put("a", b"photo")
    assert db.delete_collection("photos") and not db.delete_collection("photos")
    with pytest.raises(staticdb.InvalidError):
        photos.get("a")
    assert db.create_files("photos").get("a") is None
    orders.put(Order("user1", "order-17", 50))


def test_after_closing_nothing_can_be_used(tmp_path: Path) -> None:
    db = staticdb.open(tmp_path / "db")
    orders = db.create_collection("orders", Order)
    orders.put(Order("user1", "order-17", 50))
    db.close()
    db.close()
    calls: list[Any] = [
        db.names,
        db.stores,
        db.compact,
        lambda: db.commit(staticdb.Changes()),
        lambda: db.create_files("photos"),
        lambda: db.delete_collection("orders"),
        lambda: orders.get(("user1", "order-17")),
        lambda: orders.put(Order("user1", "order-17", 60)),
    ]
    for call in calls:
        with pytest.raises(staticdb.UnavailableError):
            call()


def test_closing_while_others_save_loses_nothing(tmp_path: Path) -> None:
    db = staticdb.open(tmp_path / "db")
    orders = db.create_collection("orders", Order)
    saved = [0] * 8
    begun = threading.Barrier(9)

    def save(number: int) -> None:
        begun.wait()
        while True:
            try:
                orders.put(Order(f"user{number}", "order", saved[number] + 1))
            except staticdb.UnavailableError:
                return
            saved[number] += 1

    threads = [threading.Thread(target=save, args=(number,)) for number in range(8)]
    for thread in threads:
        thread.start()
    begun.wait()
    time.sleep(0.2)
    closing = threading.Thread(target=db.close)
    closing.start()
    db.close()
    with staticdb.open(tmp_path / "db") as db:
        for thread in [*threads, closing]:
            thread.join()
        found = db.create_collection("orders", Order)
        assert sum(saved) > 0
        for number, count in enumerate(saved):
            order = found.get((f"user{number}", "order"))
            assert (order.price if order else 0) == count


def test_the_example_in_the_readme_works(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    readme = Path(__file__).parents[3] / "README.md"
    _, example = readme.read_text("utf-8").split("```python\n")
    monkeypatch.chdir(tmp_path)
    Path("beach.jpg").write_bytes(b"photo")
    exec(example.split("```")[0], {"__name__": "example"})
    with staticdb.open("my-data") as db:
        orders, photos = db.collection("orders", Order), db.files("photos")
        assert orders and orders.get(("user1", "order-17")) == Order("user1", "order-17", 51)
        assert photos and photos.get(("user1", "beach.jpg")) == b"photo"


# Eight threads count up, and say so only after it was saved. Every tenth time they save a large file too.
PROGRAM = """
import os, sys, threading
import staticdb
from conftest import Order

db = staticdb.open(sys.argv[1])
orders = db.create_collection("orders", Order)
files = db.create_files("files")

def count(user):
    order = orders.get((user, "order")) or Order(user, "order", 0)
    while True:
        order.price += 1
        changes = staticdb.Changes()
        changes.put(orders, order)
        if order.price % 10 == 0:
            changes.set(files, user, order.price.to_bytes(8, "little") * 50_000)
        db.commit(changes)
        os.write(1, f"{user} {order.price}\\n".encode())

for number in range(8):
    threading.Thread(target=count, args=(f"user{number}",), daemon=True).start()
sys.stdin.read()
"""


def test_nothing_is_lost_when_a_program_ends(tmp_path: Path) -> None:
    """It is killed, or it ends without closing the database, while its threads save."""
    # On Windows, `sys.executable` can be a program that only starts the real one. Killing it would end that one
    # a moment later.
    python = getattr(sys, "_base_executable", sys.executable)
    command = [python, "-c", PROGRAM, str(tmp_path / "db")]
    environment = {**os.environ, "PYTHONPATH": os.pathsep.join([str(Path(__file__).parent), *sys.path])}
    saved: dict[str, int] = {}
    for round in range(8):
        pipe = subprocess.PIPE
        with subprocess.Popen(command, stdin=pipe, stdout=pipe, env=environment) as program:
            assert program.stdin and program.stdout
            # Each time, it ends after another number of commits.
            said = [program.stdout.readline() for _ in range(20 + 37 * round)]
            is_killed = round % 2 == 0
            if is_killed:
                program.kill()
            else:
                program.stdin.close()
            assert all(said)
            said += program.stdout.readlines()
        assert is_killed or program.returncode == 0
        for line in said:
            if line.endswith(b"\n"):
                user, price = line.decode().split()
                saved[user] = int(price)
        with staticdb.open(tmp_path / "db") as db:
            orders, files = db.create_collection("orders", Order), db.create_files("files")
            for user, last in saved.items():
                order = orders.get((user, "order"))
                # It can have ended between saving and saying so.
                assert order and order.price in (last, last + 1)
                large = order.price // 10 * 10
                assert files.get(user) == (large.to_bytes(8, "little") * 50_000 if large else None)
                saved[user] = order.price
    assert len(saved) == 8
