"""Keys of all types, and wrong ones."""

import enum
from dataclasses import make_dataclass
from typing import Any

import pytest
from conftest import Order

import staticdb
from staticdb import Collection, Database

# In the order in which they are listed.
KEYS: dict[type[str | int | bytes], list[Any]] = {
    str: ["\0", " a b", "Z", "a", "order-10", "order-9", "é", "日本"],
    int: [-(2**63), -(2**32), -10, -9, -1, 0, 1, 9, 10, 255, 256, 2**63 - 1],
    bytes: [b"\0", b"\0\0", b"5", b"a", b"\x7f", b"\x80", b"\xff" * 100],
}


@pytest.mark.parametrize("first", KEYS)
@pytest.mark.parametrize("second", KEYS)
def test_keys_of_all_types(db: Database, first: type[str | int | bytes], second: type[str | int | bytes]) -> None:
    of: Any = make_dataclass("Thing", [("value", int), ("id", second), ("part", first)])
    things = db.collection("things", of, partition_key="part", id="id")
    files = db.files("files", partition_key=("part", first), id=("id", second))
    all = []
    for at, part in enumerate(KEYS[first]):
        all += [of(at * 1000 + number, id, part) for number, id in enumerate(KEYS[second])]
    for part in KEYS[first]:
        with db.transaction() as t:
            for thing in all:
                if thing.part == part:
                    t.insert(things, thing)
                    t.insert(files, bytes(thing.value % 1000), part=part, id=thing.id)
    for part in KEYS[first]:
        expected = [thing for thing in all if thing.part == part]
        assert [*things.list(part=part)] == expected
        listed = [{"part": part, "id": thing.id, "size": thing.value % 1000} for thing in expected]
        found = [*files.list(part=part)]
        assert found == listed
        assert {(type(file["part"]), type(file["id"]), type(file["size"])) for file in found} == {(first, second, int)}
    assert sorted(things.list(), key=lambda thing: thing.value) == all
    assert len([*files.list()]) == len(all)
    for thing in all:
        assert things.get(part=thing.part, id=thing.id) == thing
        assert things.delete(id=thing.id, part=thing.part)
        assert not things.delete(part=thing.part, id=thing.id)
    assert [*things.list()] == []


@pytest.mark.parametrize("type_", KEYS)
def test_an_id_alone(db: Database, type_: type[str | int | bytes]) -> None:
    of: Any = make_dataclass("Thing", [("id", type_), ("value", int)])
    things, files = db.collection("things", of, id="id"), db.files("files", id=("id", type_))
    ids = [*enumerate(KEYS[type_])]
    for value, id in ids:
        things.insert(of(id, value))
        files.insert(bytes(value), id=id)
        assert things.get(id=id) == of(id, value) and files.get(id=id) == bytes(value)
    assert sorted(things.list(), key=lambda thing: thing.value) == [of(id, value) for value, id in ids]
    expected = [{"id": id, "size": value} for value, id in ids]
    assert sorted(files.list(), key=lambda file: file["size"]) == expected
    with pytest.raises(TypeError, match="things can only be listed as a whole"):
        things.list(id=KEYS[type_][0])


class Text(str):
    pass


class Number(enum.IntEnum):
    ONE = 1


NEEDS = "orders needs user and order_id"
RANGE = r"order_id has to be between -2\^63 and 2\^63 - 1"
WRONG: list[tuple[type[Exception], str, dict[str, Any]]] = [
    (TypeError, NEEDS, {}),
    (TypeError, NEEDS, {"user": "user1"}),
    (TypeError, NEEDS, {"order_id": 17}),
    (TypeError, NEEDS, {"user": "user1", "order_id": 17, "price": 50}),
    (TypeError, NEEDS, {"usr": "user1", "order_id": 17}),
    (TypeError, "order_id has to be int, not str", {"user": "user1", "order_id": "17"}),
    (TypeError, "order_id has to be int, not bool", {"user": "user1", "order_id": True}),
    (TypeError, "order_id has to be int, not float", {"user": "user1", "order_id": 17.0}),
    (TypeError, "order_id has to be int, not NoneType", {"user": "user1", "order_id": None}),
    (TypeError, "order_id has to be int, not Number", {"user": "user1", "order_id": Number.ONE}),
    (TypeError, "user has to be str, not int", {"user": 1, "order_id": 17}),
    (TypeError, "user has to be str, not bytes", {"user": b"user1", "order_id": 17}),
    (TypeError, "user has to be str, not Text", {"user": Text("user1"), "order_id": 17}),
    (staticdb.InvalidError, RANGE, {"user": "user1", "order_id": 2**63}),
    (staticdb.InvalidError, RANGE, {"user": "user1", "order_id": -(2**63) - 1}),
    (staticdb.InvalidError, RANGE, {"user": "user1", "order_id": 10**100}),
    (staticdb.InvalidError, "cannot be empty", {"user": "", "order_id": 17}),
    (staticdb.TooLargeError, "65,529 bytes", {"user": "a" * 70_000, "order_id": 17}),
    (UnicodeEncodeError, "surrogates", {"user": "\ud800", "order_id": 17}),
]


@pytest.mark.parametrize(("error", "text", "where"), WRONG)
def test_wrong_keys_are_an_error(
    db: Database, orders: Collection[Order], error: type[Exception], text: str, where: dict[str, Any]
) -> None:
    photos = db.files("photos", partition_key="user", id=("order_id", int))
    text = text.replace("orders", "(orders|photos)")
    with db.transaction() as t:
        calls: list[Any] = [
            lambda: orders.get(**where),
            lambda: orders.get_with_version(**where),
            lambda: orders.update(**where, set={"price": 60}),
            lambda: orders.delete(**where),
            lambda: photos.get(**where),
            lambda: photos.get_stream(**where),
            lambda: photos.insert(b"photo", **where),
            lambda: photos.put(b"photo", **where),
            lambda: photos.delete(**where),
            lambda: t.update(orders, **where, set={"price": 60}),
            lambda: t.delete(orders, **where),
            lambda: t.insert(photos, b"photo", **where),
            lambda: t.put(photos, b"photo", **where),
            lambda: t.delete(photos, **where),
        ]
        for call in calls:
            with pytest.raises(error, match=text):
                call()
    assert not [*orders.list()] and not [*photos.list()]


def test_wrong_keys_in_an_object(orders: Collection[Order]) -> None:
    for error, text, where in WRONG:
        if where.keys() != {"user", "order_id"}:
            continue
        # Text that is no text cannot be MessagePack either.
        error = staticdb.StructError if error is UnicodeEncodeError else error
        for save in (orders.insert, orders.put):
            with pytest.raises(error, match=text):
                save(Order(**where, price=50))
    assert [*orders.list()] == []


def test_a_list_takes_only_the_partition_key(orders: Collection[Order], db: Database) -> None:
    """Everything that is wrong is noticed right away, not when somebody asks for the first object."""
    orders.put(Order("user1", 17, 50))
    text = "orders can only be listed by user or as a whole"
    wrong: list[tuple[type[Exception], str, dict[str, Any]]] = [
        (TypeError, text, {"order_id": 17}),
        (TypeError, text, {"user": "user1", "order_id": 17}),
        (TypeError, text, {"usr": "user1"}),
        (TypeError, "user has to be str, not int", {"user": 5}),
        (TypeError, "user has to be str, not NoneType", {"user": None}),
        (staticdb.InvalidError, "cannot be empty", {"user": ""}),
        (staticdb.TooLargeError, "65,529 bytes", {"user": "a" * 70_000}),
        (UnicodeEncodeError, "surrogates", {"user": "\ud800"}),
    ]
    for error, text, where in wrong:
        with pytest.raises(error, match=text):
            orders.list(**where)
    photos = db.files("photos", partition_key=("user", int), id="name")
    with pytest.raises(staticdb.InvalidError, match="between"):
        photos.list(user=2**63)
    with pytest.raises(TypeError, match="not bool"):
        photos.list(user=True)


def test_every_key_needs_its_name(orders: Collection[Order], db: Database) -> None:
    photos: Any = db.files("photos", partition_key="user", id="name")
    all: Any = orders
    for function in (all.get, all.get_with_version, all.delete, all.list, all.update, photos.get, photos.list):
        with pytest.raises(TypeError, match="positional argument"):
            function("user1", 17)
    with pytest.raises(TypeError, match="positional argument"):
        photos.insert(b"photo", "user1", "beach.jpg")
    with pytest.raises(TypeError, match="set"):
        all.update(user="user1", order_id=17)
    with db.transaction() as t:
        of: Any = t
        with pytest.raises(TypeError, match="positional argument"):
            of.delete(orders, "user1", 17)
        # An object has them itself.
        for wrong in ({"user": "user1"}, {"user": "user1", "order_id": 17}, {"size": 5}):
            for change in (of.insert, of.put):
                with pytest.raises(TypeError, match="orders needs only the object"):
                    change(orders, Order("user1", 17, 50), **wrong)
    assert [*orders.list()] == [*photos.list()] == []
