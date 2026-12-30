"""Lists of objects. Those of files are in `test_files`, and all types of keys in `test_keys`."""

from collections.abc import Iterator
from dataclasses import dataclass
from itertools import chain
from pathlib import Path
from threading import Barrier, Event
from typing import Any

import pytest
from conftest import Order, in_threads

import staticdb
from staticdb import Collection, Database

# A list is read in parts of at most 1,000 objects.
MANY = 2500


def put_all(db: Database, orders: Collection[Order], user: str, numbers: range) -> list[Order]:
    all = [Order(user, number, number) for number in numbers]
    with db.transaction() as t:
        for order in all:
            t.put(orders, order)
    return all


def test_a_list_has_everything_in_order(db: Database, orders: Collection[Order]) -> None:
    assert [*orders.list()] == [*orders.list(user="user1")] == []
    first = put_all(db, orders, "user1", range(-10, MANY))
    second = put_all(db, orders, "user2", range(20))
    # The keys of others are not in it, however similar they are.
    others = db.collection("others", Order, partition_key="user", id="order_id")
    put_all(db, others, "user1", range(5))
    put_all(db, orders, "user", range(5))
    assert [*orders.list(user="user1")] == first and [*orders.list(user="user2")] == second
    assert [*orders.list(user="user3")] == []
    assert len([*orders.list()]) == len(first) + len(second) + 5
    assert orders.delete(user="user1", order_id=0)
    first.remove(Order("user1", 0, 0))
    assert [*orders.list(user="user1")] == first
    listed = orders.list(user="user2")
    assert iter(listed) is listed and next(listed) == second[0] and [*listed] == second[1:]
    # The end is the end.
    assert [next(listed, None) for _ in range(3)] == [None] * 3


def test_large_objects_in_a_list(db: Database) -> None:
    @dataclass
    class Note:
        id: int
        text: str

    notes = db.collection("notes", Note, id="id")
    all = [Note(number, str(number) * size) for number, size in enumerate((10, 300_000, 0, 1_000_000))]
    for note in all:
        notes.put(note)
    assert sorted(notes.list(), key=lambda note: note.id) == all


def test_an_object_that_does_not_fit(db: Database, orders: Collection[Order]) -> None:
    """It gives an error once. After that, the list goes on, and nothing else is left out."""

    @dataclass
    class Text:
        user: str
        order_id: int
        price: str

    texts = db.collection("orders", Text)
    all = put_all(db, orders, "user1", range(6))
    for number in (2, 5):
        texts.put(Text("user1", number, "cheap"))
    for listed in (orders.list(user="user1"), orders.list()):
        found: list[Order | None] = []
        while len(found) < 6:
            try:
                found.append(next(listed))
            except staticdb.StructError as error:
                assert "price" in str(error)
                found.append(None)
        assert found == [all[0], all[1], None, all[3], all[4], None]
        assert next(listed, None) is None
    with pytest.raises(staticdb.StructError):
        [*orders.list(user="user1")]


def rest_of(listed: Iterator[Order], error: type[Exception]) -> int:
    """What is left of the part in memory. After that, it says again and again that something is wrong."""
    count = 0
    with pytest.raises(error):
        for _ in listed:
            count += 1
    for _ in range(3):
        with pytest.raises(error):
            next(listed)
    return count


@pytest.mark.parametrize("where", [{"user": "user1"}, {}])
def test_a_list_after_dropping_and_closing(tmp_path: Path, where: Any) -> None:
    """It never ends as if it was complete."""
    with staticdb.open(tmp_path / "db") as db:
        for name in ("dropped", "closed"):
            orders = db.collection(name, Order, partition_key="user", id="order_id")
            all = put_all(db, orders, "user1", range(MANY))
            begun, new = orders.list(**where), orders.list(**where)
            assert next(begun) == all[0]
            if name == "dropped":
                assert db.drop(name)
                error: type[Exception] = staticdb.InvalidError
            else:
                db.close()
                error = staticdb.UnavailableError
            assert 0 < rest_of(begun, error) < MANY - 1
            assert rest_of(new, error) == 0


def test_lists_while_others_save(db: Database, orders: Collection[Order]) -> None:
    """What is there all the time comes exactly once, and nothing comes twice."""
    steady = put_all(db, orders, "user1", range(0, 2 * MANY, 2))
    has_ended = Event()

    def save() -> None:
        round = 0
        while not has_ended.is_set():
            round += 1
            with db.transaction() as t:
                for number in range(1, 2 * MANY, 50):
                    if (number + round) % 3:
                        t.put(orders, Order("user1", number, round))
                    else:
                        t.delete(orders, user="user1", order_id=number)

    def read() -> None:
        try:
            for round in range(12):
                # The whole collection is in one folder here, and has one partition key.
                found = [*(orders.list(user="user1") if round % 2 else orders.list())]
                numbers = [order.order_id for order in found]
                assert numbers == sorted({*numbers})
                assert [order for order in found if order.order_id % 2 == 0] == steady
        finally:
            has_ended.set()

    in_threads(save, read)


def test_threads_that_share_a_list(db: Database, orders: Collection[Order]) -> None:
    """Together they get everything exactly once, and each of them comes to the end."""
    put_all(db, orders, "user1", range(MANY))
    photos = db.files("photos", partition_key="user", id=("number", int))
    with db.transaction() as t:
        for number in range(MANY):
            t.put(photos, b"", user="user1", number=number)
    for listed, alone in ((orders.list(user="user1"), orders.list()), (photos.list(), photos.list())):
        start = Barrier(4)
        found: list[list[Any]] = []

        def take() -> None:
            start.wait()
            found.append([*listed])

        in_threads(take, take, take, take)
        assert sorted(chain(*found), key=repr) == sorted(alone, key=repr)
