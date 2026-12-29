"""Objects of dataclasses, their versions, and changing single fields."""

import datetime
import enum
import uuid
from dataclasses import dataclass, field, replace
from typing import Any

import pytest
from conftest import Order

import staticdb
from staticdb import Collection, Database, _native


class Color(enum.Enum):
    RED = "red"


@dataclass(frozen=True, slots=True)
class Item:
    name: str
    price: float


@dataclass
class Everything:
    id: bytes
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


NOW = datetime.datetime.now(datetime.timezone.utc)
ITEMS = [Item("é", 1.5), Item("", 2)]
EVERYTHING = Everything(
    b"\0\xff", Color.RED, NOW, uuid.uuid4(), ITEMS, {"a": -1}, (1, "b"), 2**64 - 1, b"\x80", "h", is_new=False
)


def saved_bytes(orders: Collection[Any], user: str = "user1", order_id: int = 17) -> bytes | None:
    return orders._native.get((user, order_id))


def save_bytes(orders: Collection[Any], data: bytes, user: str = "user1", order_id: int = 17) -> None:
    changes = _native.Changes()
    changes.set(orders._native, (user, order_id), data)
    orders._native.commit(changes)


def test_objects_come_back_as_they_were(db: Database, orders: Collection[Order]) -> None:
    order = Order("user1", 17, 50)
    orders.insert(order)
    assert orders.get(user="user1", order_id=17) == orders.get(order_id=17, user="user1") == order
    assert orders.get(user="user2", order_id=17) is None and orders.get(user="user1", order_id=18) is None
    with pytest.raises(staticdb.ExistsError, match="there is one with the same keys already"):
        orders.insert(Order("user1", 17, 60))
    assert orders.get(user="user1", order_id=17) == order
    orders.put(Order("user1", 17, 60))
    orders.put(Order("user1", 18, 70))
    assert orders.get(user="user1", order_id=17) == Order("user1", 17, 60)
    assert orders.delete(user="user1", order_id=17)
    assert not orders.delete(user="user1", order_id=17)
    assert orders.get(user="user1", order_id=17) is None
    orders.insert(order)
    assert [*orders.list()] == [order, Order("user1", 18, 70)]

    all = db.collection("all", Everything, id="id")
    all.put(EVERYTHING)
    assert all.get(id=b"\0\xff") == EVERYTHING and [*all.list()] == [EVERYTHING]


def test_rust_reads_the_same_bytes(orders: Collection[Order]) -> None:
    """The same bytes are in a test in Rust. They never change."""
    data = b"\x83\xa4user\xa5user1\xa8order_id\x11\xa5price\xcd\x03\xe8"
    order = Order(user="user1", order_id=17, price=1000)
    orders.put(order)
    assert saved_bytes(orders) == data
    orders.update(user="user1", order_id=17, set={"price": 5})
    orders.update(user="user1", order_id=17, set={"price": 1000})
    assert saved_bytes(orders) == data
    save_bytes(orders, data, "user2", 18)
    assert orders.get(user="user2", order_id=18) == order


def test_a_dataclass_can_change_later(db: Database, orders: Collection[Order]) -> None:
    @dataclass
    class New:
        user: str
        order_id: int
        note: str = "none"

    @dataclass
    class Wrong:
        user: str
        order_id: int
        price: str

    orders.put(Order("user1", 17, 50))
    assert db.collection("orders", New).get(user="user1", order_id=17) == New("user1", 17, "none")
    wrong = db.collection("orders", Wrong)
    with pytest.raises(staticdb.StructError, match="price"):
        wrong.get(user="user1", order_id=17)
    with pytest.raises(staticdb.StructError, match="price"):
        wrong.get_with_version(user="user1", order_id=17)
    # What it is after the change has to fit, and not what it was before.
    wrong.update(user="user1", order_id=17, set={"price": "50"})
    assert wrong.get(user="user1", order_id=17) == Wrong("user1", 17, "50")


BAD_PRICES: list[Any] = ["60", None, 60.0, 2**64, "\ud800", object(), b"60", Order("user1", 17, 60)]


def test_what_could_not_be_read_is_not_saved(db: Database, orders: Collection[Order]) -> None:
    orders.put(Order("user1", 17, 50))
    found = orders.get_with_version(user="user1", order_id=17)
    assert found
    for price in BAD_PRICES:
        bad = Order("user1", 17, price)
        with db.transaction() as t:
            changes: list[Any] = [
                lambda: orders.put(bad),
                lambda: orders.insert(bad),
                lambda: orders.replace(bad, found[1]),
                lambda: orders.update(user="user1", order_id=17, set={"price": price}),
                lambda: t.put(orders, bad),
                lambda: t.insert(orders, bad),
                lambda: t.replace(orders, bad, found[1]),
                lambda: t.update(orders, user="user1", order_id=17, set={"price": price}),
            ]
            for change in changes:
                with pytest.raises(staticdb.StructError):
                    change()

    @dataclass
    class More(Order):
        note: str

    with pytest.raises(TypeError, match="has to be of Order, not More"):
        orders.put(More("user1", 17, 60, "would be lost"))
    # Nothing was saved, not even the same again.
    assert orders.get_with_version(user="user1", order_id=17) == found == (Order("user1", 17, 50), found[1])


def test_only_the_current_version_is_replaced(orders: Collection[Order]) -> None:
    assert orders.get_with_version(user="user1", order_id=17) is None
    orders.put(Order("user1", 17, 50))
    found = orders.get_with_version(user="user1", order_id=17)
    assert found
    order, version = found
    assert found == orders.get_with_version(user="user1", order_id=17)
    order.price += 1
    orders.replace(order, version)
    with pytest.raises(staticdb.ChangedError):
        orders.replace(Order("user1", 17, 0), version)
    assert orders.get(user="user1", order_id=17) == Order("user1", 17, 51)
    newer = orders.get_with_version(user="user1", order_id=17)
    assert newer and newer[1] != version
    # It never comes back by itself, and another object has other versions.
    assert orders.delete(user="user1", order_id=17)
    orders.put(Order("user1", 18, 1))
    for order_id in (17, 18):
        with pytest.raises(staticdb.ChangedError):
            orders.replace(Order("user1", order_id, 0), newer[1])
    # Without a version, it would be a `put`.
    nothing: Any = None
    with pytest.raises(TypeError, match="Version"):
        orders.replace(Order("user1", 18, 0), nothing)
    assert [*orders.list()] == [Order("user1", 18, 1)]


def test_an_update_changes_only_its_fields(db: Database) -> None:
    all = db.collection("all", Everything, id="id")
    all.insert(EVERYTHING)
    later = NOW + datetime.timedelta(days=1)
    steps: list[dict[str, Any]] = [
        {"nothing": 5},
        {"nothing": None},
        {"when": later, "is_new": True},
        {"items": [Item("new", 3.5)], "uuid": uuid.uuid4()},
        {"counts": {}, "pair": (2, "c"), "largest": 0, "data": b"", "_hidden": "é"},
        {},
    ]
    expected = EVERYTHING
    for step in steps:
        all.update(id=EVERYTHING.id, set=step)
        expected = replace(expected, **step)
        assert all.get(id=EVERYTHING.id) == expected


def test_an_update_keeps_what_the_class_does_not_know(orders: Collection[Order]) -> None:
    """Rust programs can save what Python would write in another way."""
    start = b"\xa4user\xa5user1\xa8order_id\x11"
    # A number with 4 bytes, one that is longer than needed, an extension, a map with numbers as keys, and a
    # time with nanoseconds.
    unknown = (
        b"\xa1a\xca\x3f\x80\x00\x00\xa1b\xcd\x00\x05\xa1c\xd4\x07\x00\xa1d\x82\x01\x02\x92\x01\x02\xc0"
        b"\xa1e\xd7\xff\x00\x00\x00\x04\x00\x00\x00\x01"
    )
    save_bytes(orders, b"\x88" + start + b"\xa5price\x32" + unknown)
    assert orders.get(user="user1", order_id=17) == Order("user1", 17, 50)
    orders.update(user="user1", order_id=17, set={"price": 60})
    assert saved_bytes(orders) == b"\x88" + start + b"\xa5price\x3c" + unknown


def test_an_update_can_add_a_field(db: Database, orders: Collection[Order]) -> None:
    @dataclass
    class Address:
        city: str
        zip: str | None = None

    @dataclass
    class New(Order):
        address: Address
        due: datetime.date | None = None

    orders.put(Order("user1", 17, 50))
    new = db.collection("orders", New)
    with pytest.raises(staticdb.StructError, match="address"):
        new.get(user="user1", order_id=17)
    # The field that is needed is still missing.
    with pytest.raises(staticdb.StructError, match="address"):
        new.update(user="user1", order_id=17, set={"price": 60})
    due = datetime.date(2026, 12, 31)
    new.update(user="user1", order_id=17, set={"address": Address("Dublin"), "due": due})
    assert new.get(user="user1", order_id=17) == New("user1", 17, 50, Address("Dublin"), due)
    # Older programs change their fields and keep the new ones.
    orders.update(user="user1", order_id=17, set={"price": 60})
    assert new.get(user="user1", order_id=17) == New("user1", 17, 60, Address("Dublin"), due)
    wrong: list[Any] = ["Dublin", {"town": "Dublin"}, None, due]
    for address in wrong:
        with pytest.raises(staticdb.StructError, match="address"):
            new.update(user="user1", order_id=17, set={"price": 70, "address": address})
    assert new.get(user="user1", order_id=17) == New("user1", 17, 60, Address("Dublin"), due)


def test_what_an_update_refuses(db: Database, orders: Collection[Order]) -> None:
    orders.put(Order("user1", 17, 50))
    before = orders.get_with_version(user="user1", order_id=17)
    wrong: list[tuple[str, Any]] = [
        ("Order has no field prise", {"prise": 60}),
        ("Order has no field prise", {"price": 60, "prise": 60}),
        ("Order has no field 5", {5: 60}),
        ("order_id cannot change, because it says which one it is", {"price": 60, "order_id": 18}),
        ("order_id cannot change, because it says which one it is", {"order_id": 17}),
        ("user cannot change, because it says which one it is", {"user": "user2"}),
    ]
    with db.transaction() as t:
        for text, set in wrong:
            for order_id in (17, 18):
                with pytest.raises(staticdb.InvalidError, match=text):
                    orders.update(user="user1", order_id=order_id, set=set)
                with pytest.raises(staticdb.InvalidError, match=text):
                    t.update(orders, user="user1", order_id=order_id, set=set)
    with pytest.raises(staticdb.NotFoundError, match="there is none with these keys"):
        orders.update(user="user1", order_id=18, set={"price": 60})
    assert orders.get_with_version(user="user1", order_id=17) == before
    assert len([*orders.list()]) == 1
    # What is saved there is no object.
    save_bytes(orders, b"\x93\x01\x02\x03", "user1", 19)
    with pytest.raises(staticdb.StructError):
        orders.update(user="user1", order_id=19, set={"price": 60})


def test_an_update_begins_again(orders: Collection[Order], monkeypatch: pytest.MonkeyPatch) -> None:
    """Somebody else is faster, twice. The third time, the object is gone."""
    orders.put(Order("user1", 17, 50))
    change, others = orders._objects.change, [Order("user1", 17, 51), Order("user1", 17, 52)]
    seen = []

    def slow(data: bytes, set: Any) -> bytes:
        seen.append(orders._objects.from_bytes(data).price)
        if others:
            orders.put(others.pop(0))
        return change(data, set)

    monkeypatch.setattr(orders._objects, "change", slow)
    orders.update(user="user1", order_id=17, set={"price": 60})
    assert seen == [50, 51, 52] and orders.get(user="user1", order_id=17) == Order("user1", 17, 60)

    def too_late(data: bytes, set: Any) -> bytes:
        assert orders.delete(user="user1", order_id=17)
        return change(data, set)

    monkeypatch.setattr(orders._objects, "change", too_late)
    with pytest.raises(staticdb.NotFoundError):
        orders.update(user="user1", order_id=17, set={"price": 70})
    assert orders.get(user="user1", order_id=17) is None
