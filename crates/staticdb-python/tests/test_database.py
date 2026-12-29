"""The database itself: folders, closing, and programs that are killed."""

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
from staticdb import Folder


def test_a_database_can_be_opened_again(tmp_path: Path) -> None:
    # Each gets a share that fits its limit, so both get about the same.
    folders = [Folder(tmp_path / name, limit=5 << 30) for name in ("one", "two")]
    all = [Order(f"user{number:02}", 1, number) for number in range(50)]
    with staticdb.open(*folders, cache_memory=0) as db:
        orders = db.collection("orders", Order, partition_key="user", id="order_id")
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
        orders = db.collection("orders", Order)
        assert [orders.get(user=order.user, order_id=1) for order in all] == all
        assert sorted(orders.list(), key=lambda order: order.user) == all
        assert db.missing() == []
    with pytest.raises(staticdb.MissingError):
        staticdb.open(folders[0])
    with staticdb.open(folders[0], without_missing=True) as db:
        assert db.missing() == [2]
        orders = db.collection("orders", Order)
        results = []
        for order in all:
            try:
                results.append(orders.get(user=order.user, order_id=1) == order)
                assert [*orders.list(user=order.user)] == [order]
            except staticdb.UnavailableError:
                results.append(False)
        assert True in results and False in results
        with pytest.raises(staticdb.UnavailableError):
            orders.list()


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
            db.files("photos", id="name").put(bytes(1001), name="a")


def test_a_config_file_has_the_folders_and_settings(tmp_path: Path) -> None:
    config = tmp_path / "shop.toml"
    config.write_text("""
        largest_value = "1 KB"
        folders = [{ path = "one", limit = "5 GB" }, { path = "two" }]
    """)
    with staticdb.open(config) as db:
        assert [store.limit == 5 << 30 for store in db.stores()] == [True, False]
        with pytest.raises(staticdb.TooLargeError):
            db.files("photos", id="name").put(bytes(1025), name="a")
    assert sorted(path.name for path in tmp_path.iterdir()) == ["one", "shop.toml", "two"]

    with pytest.raises(staticdb.InvalidError, match="alone"):
        staticdb.open(config, cache_memory=0)
    with pytest.raises(staticdb.InvalidError, match="alone"):
        staticdb.open(config, tmp_path / "one")
    config.write_text('folders = [{ path = "one", limit = 5 }]')
    with pytest.raises(staticdb.ConfigError, match="shop.toml, line 1: .* like \"500 GB\""):
        staticdb.open(config)
    with pytest.raises(staticdb.ConfigError, match="could not be read"):
        staticdb.open(tmp_path / "other.toml")


def test_after_closing_nothing_can_be_used(tmp_path: Path) -> None:
    db = staticdb.open(tmp_path / "db")
    orders = db.collection("orders", Order, partition_key="user", id="order_id")
    photos = db.files("photos", id="name")
    order = Order("user1", 17, 50)
    orders.put(order)
    found = orders.get_with_version(user="user1", order_id=17)
    assert found
    db.close()
    db.close()

    def empty() -> None:
        with db.transaction():
            pass

    calls: list[Any] = [
        db.names,
        db.stores,
        db.compact,
        db.missing,
        empty,
        lambda: db.collection("orders", Order),
        lambda: db.files("others", id="name"),
        lambda: db.drop("orders"),
        lambda: orders.get(user="user1", order_id=17),
        lambda: orders.insert(Order("user1", 18, 60)),
        lambda: orders.put(order),
        lambda: orders.update(user="user1", order_id=17, set={"price": 60}),
        lambda: orders.replace(order, found[1]),
        lambda: orders.delete(user="user1", order_id=17),
        lambda: orders.list(user="user1"),
        lambda: orders.list(),
        lambda: photos.insert(b"photo", name="a"),
        lambda: photos.get_stream(name="a"),
    ]
    for call in calls:
        with pytest.raises(staticdb.UnavailableError):
            call()


def test_closing_while_others_save_loses_nothing(tmp_path: Path) -> None:
    db = staticdb.open(tmp_path / "db")
    orders = db.collection("orders", Order, partition_key="user", id="order_id")
    saved = [0] * 8
    begun = threading.Barrier(9)

    def save(number: int) -> None:
        begun.wait()
        while True:
            try:
                orders.put(Order(f"user{number}", 1, saved[number] + 1))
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
        found = db.collection("orders", Order)
        assert sum(saved) > 0
        for number, count in enumerate(saved):
            order = found.get(user=f"user{number}", order_id=1)
            assert (order.price if order else 0) == count


def test_the_example_in_the_readme_works(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    readme = Path(__file__).parents[3] / "README.md"
    _, example = readme.read_text("utf-8").split("```python\n")
    monkeypatch.chdir(tmp_path)
    Path("beach.jpg").write_bytes(b"photo")
    exec(example.split("```")[0], {"__name__": "example"})
    with staticdb.open("my-data") as db:
        orders, photos = db.collection("orders", Order), db.files("photos")
        assert [*orders.list()] == [Order("user1", 17, 61), Order("user1", 18, 20)]
        assert [*photos.list()] == [{"user": "user1", "name": "beach.jpg", "size": 5}]


# Eight threads count up, and say so only after it was saved. Every tenth time they save a large file too.
PROGRAM = """
import os, sys, threading
import staticdb
from conftest import Order

db = staticdb.open(sys.argv[1])
orders = db.collection("orders", Order, partition_key="user", id="order_id")
files = db.files("files", id="user")

def count(user):
    order = orders.get(user=user, order_id=1) or Order(user, 1, 0)
    while True:
        order.price += 1
        with db.transaction() as t:
            t.put(orders, order)
            if order.price % 10 == 0:
                t.put(files, order.price.to_bytes(8, "little") * 50_000, user=user)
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
            orders, files = db.collection("orders", Order), db.files("files")
            for user, last in saved.items():
                order = orders.get(user=user, order_id=1)
                # It can have ended between saving and saying so.
                assert order and order.price in (last, last + 1)
                large = order.price // 10 * 10
                assert files.get(user=user) == (large.to_bytes(8, "little") * 50_000 if large else None)
                saved[user] = order.price
    assert len(saved) == 8
