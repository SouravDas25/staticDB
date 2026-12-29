"""Objects of dataclasses, and their versions."""

import datetime
import enum
import threading
import uuid
from dataclasses import dataclass, field
from typing import Any

import pytest
from conftest import Order

import staticdb
from staticdb import Changes, Database, Key, PartitionKey


class Color(enum.Enum):
    RED = "red"


@dataclass(frozen=True, slots=True)
class Item:
    name: str
    price: float


@dataclass
class Everything:
    id: Key[bytes]
    color: Color
    when: datetime.datetime
    uuid: uuid.UUID
    items: list[Item]
    counts: dict[str, int]
    pair: tuple[int, str]
    largest: int
    data: bytes
    _hidden: str
    nothing: int | None = None
    is_new: bool = field(default=True, kw_only=True)


def test_objects_come_back_as_they_were(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    order = Order("user1", "order-17", 50)
    orders.put(order)
    assert orders.get(("user1", "order-17")) == order
    assert orders.get(("user2", "order-17")) is None
    orders.put(Order("user1", "order-17", 60))
    assert orders.get(("user1", "order-17")) == Order("user1", "order-17", 60)
    orders.delete(("user1", "order-17"))
    orders.delete(("user1", "order-17"))
    assert orders.get(("user1", "order-17")) is None

    all = db.create_collection("all", Everything)
    now = datetime.datetime.now(datetime.timezone.utc)
    items = [Item("é", 1.5), Item("", 2)]
    one = Everything(
        b"\0\xff", Color.RED, now, uuid.uuid4(), items, {"a": -1}, (1, "b"), 2**64 - 1, b"\x80", "h", is_new=False
    )
    all.put(one)
    assert all.get(b"\0\xff") == one


def test_rust_reads_the_same_bytes(db: Database) -> None:
    """The same bytes are in the test `the_bytes_are_message_pack` in Rust. They never change."""
    orders = db.create_collection("orders", Order)
    orders.put(Order("user1", "é", 1000))
    files = db.files("orders")
    assert files and orders.name == files.name == "orders"
    assert files.get(("user1", "é")) == b"\x83\xa4user\xa5user1\xa2id\xa2\xc3\xa9\xa5price\xcd\x03\xe8"


def test_a_dataclass_can_change_later(db: Database) -> None:
    @dataclass
    class New:
        user: PartitionKey[str]
        id: Key[str]
        note: str = "none"

    @dataclass
    class Wrong:
        user: PartitionKey[str]
        id: Key[str]
        price: str

    db.create_collection("orders", Order).put(Order("user1", "order-17", 50))
    new = db.create_collection("orders", New)
    assert new.get(("user1", "order-17")) == New("user1", "order-17", "none")
    wrong = db.collection("orders", Wrong)
    assert wrong
    with pytest.raises(staticdb.StructError, match="price"):
        wrong.get(("user1", "order-17"))
    with pytest.raises(staticdb.StructError, match="price"):
        wrong.get_with_version(("user1", "order-17"))


def test_what_could_not_be_read_is_not_saved(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    orders.put(Order("user1", "order-17", 50))
    bad: list[Any] = ["60", None, 60.0, 2**64, "\ud800", object()]
    for price in bad:
        with pytest.raises(staticdb.StructError):
            orders.put(Order("user1", "order-17", price))
    keys: list[Any] = [17, None, b"order-17"]
    for id in keys:
        with pytest.raises((staticdb.StructError, TypeError)):
            orders.put(Order("user1", id, 60))
    with pytest.raises(staticdb.InvalidError):
        orders.put(Order("user1", "", 60))

    @dataclass
    class More(Order):
        note: str

    with pytest.raises(TypeError, match="has to be of Order, not More"):
        orders.put(More("user1", "order-17", 60, "would be lost"))
    assert orders.get(("user1", "order-17")) == Order("user1", "order-17", 50)


def test_a_dataclass_needs_a_key(db: Database) -> None:
    @dataclass
    class NoKey:
        id: PartitionKey[str]

    @dataclass
    class TwoKeys:
        id: Key[str]
        other: Key[str]

    @dataclass
    class Number:
        id: Key[int]  # type: ignore[type-var]

    class NoDataclass:
        id: Key[str]

    for of in (NoKey, TwoKeys, Number, NoDataclass, Order("a", "b", 1)):
        with pytest.raises(TypeError):
            db.create_collection("wrong", of)  # type: ignore[arg-type]
    assert db.names() == []


def test_an_address_has_to_fit(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    photos = db.create_files("photos")
    for address in ("user1", b"user1", ("", "a"), ("user1", "")):
        with pytest.raises(staticdb.InvalidError):
            orders.get(address)
    with pytest.raises(staticdb.InvalidError):
        photos.get(("user1", "a"))
    wrong: list[Any] = [5, None, ["user1", "a"], ("user1", 5), ("user1",), ("user1", "a", "b")]
    for address in wrong:
        with pytest.raises((TypeError, ValueError)):
            orders.get(address)
    with pytest.raises(staticdb.TooLargeError):
        photos.get("a" * 70_000)


def test_only_the_current_version_is_replaced(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    address = ("user1", "order-17")
    assert orders.get_with_version(address) is None
    orders.put(Order(*address, 50))
    found = orders.get_with_version(address)
    assert found
    order, version = found
    assert found == orders.get_with_version(address)
    order.price += 1
    orders.replace(order, version)
    with pytest.raises(staticdb.ChangedError):
        orders.replace(Order(*address, 0), version)
    assert orders.get(address) == Order(*address, 51)
    newer = orders.get_with_version(address)
    assert newer and newer[1] != version


def test_no_change_gets_lost(db: Database) -> None:
    """Many threads count up the same number."""
    orders = db.create_collection("orders", Order)
    address = ("user1", "counter")
    orders.put(Order(*address, 0))
    problems = []

    def count() -> None:
        try:
            for _ in range(25):
                while found := orders.get_with_version(address):
                    order, version = found
                    order.price += 1
                    try:
                        orders.replace(order, version)
                        break
                    except staticdb.ChangedError:
                        pass
        except Exception as error:
            problems.append(error)

    threads = [threading.Thread(target=count) for _ in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert not problems
    assert orders.get(address) == Order(*address, 200)


def test_changes_are_saved_together_or_not_at_all(db: Database) -> None:
    orders = db.create_collection("orders", Order)
    photos = db.create_files("photos")
    orders.put(Order("user1", "old", 1))
    found = orders.get_with_version(("user1", "old"))
    assert found
    changes = Changes()
    changes.replace(orders, Order("user1", "old", 2), found[1])
    changes.put(orders, Order("user1", "new", 3))
    changes.set(photos, "user1", b"photo")
    with pytest.raises(staticdb.InvalidError):
        changes.put(orders, Order("user2", "new", 3))
    orders.put(Order("user1", "old", 5))
    for _ in range(2):
        with pytest.raises(staticdb.ChangedError):
            db.commit(changes)
    assert orders.get(("user1", "new")) is None and photos.get("user1") is None

    changes = Changes()
    changes.delete(orders, ("user1", "old"))
    changes.put(orders, Order("user1", "new", 3))
    changes.set(photos, "user1", b"photo")
    db.commit(changes)
    assert orders.get(("user1", "old")) is None
    assert orders.get(("user1", "new")) == Order("user1", "new", 3)
    assert photos.get("user1") == b"photo"
    changes.delete(photos, "user1")
    db.commit(changes)
    assert photos.get("user1") is None
