"""How collections are found, made and dropped."""

from dataclasses import dataclass, make_dataclass
from pathlib import Path
from typing import Any, Optional

import pytest
from conftest import Order

import staticdb
from staticdb import Collection, Database


@dataclass
class Other:
    order_id: str
    user: str
    price: int


def test_a_collection_is_found_or_made(tmp_path: Path) -> None:
    @dataclass
    class Quoted:
        user: "str"
        order_id: "int"

    order = Order("user1", 17, 50)
    for round in range(3):
        with staticdb.open(tmp_path / "db") as db:
            if round == 0:
                assert db.names() == []
                db.collection("orders", Order, partition_key="user", id="order_id").put(order)
                db.files("photos", partition_key=("user", bytes), id=("photo_id", int))
                db.collection("users", Order, id="user")
                db.files("notes", id="name").put(b"note", name="a")
            assert db.names() == ["notes", "orders", "photos", "users"]
            with_names = db.collection("orders", Order, partition_key="user", id="order_id")
            for orders in (db.collection("orders", Order), with_names):
                assert orders.name == "orders" and repr(orders) == "<Collection 'orders'>"
                assert [*orders.list(user="user1")] == [order]
            assert [*db.collection("orders", Quoted).list()] == [Quoted("user1", 17)]
            for photos in (db.files("photos"), db.files("photos", partition_key=("user", bytes), id=("photo_id", int))):
                assert photos.get(user=b"user1", photo_id=5) is None and repr(photos) == "<Files 'photos'>"
            assert db.collection("users", Order, id="user").get(user="user1") is None
            for notes in (db.files("notes"), db.files("notes", id="name"), db.files("notes", id=("name", str))):
                assert notes.get(name="a") == b"note"


ORDERS = 'orders is there already, for objects with partition_key="user" (str) and id="order_id" (int)'
USERS = 'users is there already, for objects with id="user" (str)'
PHOTOS = 'photos is there already, for files with partition_key="user" (str) and id="photo_id" (int)'


@pytest.mark.usefixtures("orders")
def test_other_keys_are_an_error(db: Database) -> None:
    db.collection("users", Order, id="user")
    db.files("photos", partition_key="user", id=("photo_id", int))
    photo_id = ("photo_id", int)
    calls: list[tuple[str, Any]] = [
        (ORDERS, lambda: db.collection("orders", Order, partition_key="order_id", id="user")),
        (ORDERS, lambda: db.collection("orders", Order, partition_key="user", id="price")),
        (ORDERS, lambda: db.collection("orders", Order, id="order_id")),
        (ORDERS, lambda: db.collection("orders", Order, partition_key="user")),
        # The class has other types, or not the right fields.
        (ORDERS, lambda: db.collection("orders", Other, partition_key="user", id="order_id")),
        (ORDERS, lambda: db.collection("orders", Other)),
        (ORDERS, lambda: db.collection("orders", make_dataclass("NoUser", [("order_id", int)]))),
        (ORDERS, lambda: db.files("orders")),
        (ORDERS, lambda: db.files("orders", partition_key="user", id=("order_id", int))),
        (USERS, lambda: db.collection("users", Order, partition_key="user", id="order_id")),
        (USERS, lambda: db.collection("users", Order, partition_key="user")),
        (USERS, lambda: db.collection("users", Order, id="order_id")),
        (USERS, lambda: db.collection("users", make_dataclass("Number", [("user", int)]))),
        (PHOTOS, lambda: db.files("photos", partition_key="user", id="photo_id")),
        (PHOTOS, lambda: db.files("photos", partition_key="name", id=photo_id)),
        (PHOTOS, lambda: db.files("photos", id=photo_id)),
        (PHOTOS, lambda: db.files("photos", partition_key="user")),
        (PHOTOS, lambda: db.collection("photos", make_dataclass("Photo", [("user", str), photo_id]))),
    ]
    for text, call in calls:
        with pytest.raises(staticdb.InvalidError) as caught:
            call()
        assert str(caught.value) == text


def test_what_cannot_be_made(db: Database) -> None:
    class NoDataclass:
        id: str

    optional: Any = Optional[str]
    keys: Any
    for keys in ({}, {"partition_key": "user"}):
        for make in (lambda: db.collection("orders", Order, **keys), lambda: db.files("photos", **keys)):
            with pytest.raises(staticdb.InvalidError, match='there is no .* yet.*id="..."'):
                make()
    of: Any
    for of in (NoDataclass, Order("a", 1, 1), int, None):
        with pytest.raises(TypeError, match="is not a dataclass"):
            db.collection("wrong", of, id="id")
    for keys in ({"id": "oder_id"}, {"id": "order_id", "partition_key": "usr"}):
        with pytest.raises(TypeError, match="Order has no field (oder_id|usr)"):
            db.collection("wrong", Order, **keys)
    types: list[Any] = [float, bool, optional, list[str], Any, None, str | int]
    for ty in types:
        of = make_dataclass("Wrong", [("good", str), ("bad", ty)])
        for keys in ({"id": "bad"}, {"partition_key": "bad", "id": "good"}):
            with pytest.raises(TypeError, match="bad is a key, so it has to be str, int or bytes"):
                db.collection("wrong", of, **keys)
        with pytest.raises(TypeError, match="bad is a key, so it has to be str, int or bytes"):
            db.files("wrong", id=("bad", ty))
    # These have another meaning in `update`, and in `insert` and `list` of files.
    of = make_dataclass("Names", [("set", str), ("size", int), ("id", str)])
    for keys in ({"id": "set"}, {"partition_key": "set", "id": "size"}):
        with pytest.raises(staticdb.InvalidError, match="cannot be called set"):
            db.collection("wrong", of, **keys)
    for name in ("set", "size"):
        for keys in ({"id": name}, {"partition_key": name, "id": "name"}):
            with pytest.raises(staticdb.InvalidError, match=f"cannot be called {name}"):
                db.files("wrong", **keys)
    for keys in ({"id": "id", "partition_key": "id"}, {"id": ""}, {"id": "a\n"}):
        with pytest.raises(staticdb.InvalidError):
            db.files("wrong", **keys)
    with pytest.raises(staticdb.InvalidError):
        db.files("", id="name")
    assert db.names() == []
    assert db.collection("sizes", of, partition_key="size", id="id").get(size=5, id="a") is None


def test_every_other_name_can_be_a_key(db: Database) -> None:
    """Also those that the functions use themselves."""
    names = ("self", "file", "of", "object", "collection", "value", "to", "where", "is_new", "version")
    for name in names:
        of: Any = make_dataclass("Thing", [(name, str), ("id", int), ("count", int)])
        things = db.collection(f"things {name}", of, partition_key=name, id="id")
        files = db.files(f"files {name}", partition_key=name, id=("id", int))
        where: Any = {name: "a", "id": 1}
        things.insert(of("a", 1, 5))
        things.update(**where, set={"count": 6})
        files.insert(b"1", **where)
        files.put(b"12", size=2, **where)
        with db.transaction() as t:
            t.update(things, **where, set={"count": 7})
            t.put(files, b"123", **where)
            t.insert(files, b"4", **{**where, "id": 2})
            t.delete(files, **{**where, "id": 3})
        assert things.get(**where) == of("a", 1, 7) and files.get(**where) == b"123"
        assert [*files.list(**{name: "a"})] == [{**where, "size": 3}, {**where, "id": 2, "size": 1}]
        assert things.delete(**where) and files.delete(**where)


def test_a_dropped_collection_is_gone(db: Database, orders: Collection[Order]) -> None:
    photos = db.files("photos", id="name")
    photos.put(b"photo", name="a")
    orders.put(Order("user1", 17, 50))
    assert db.drop("photos") and not db.drop("photos") and db.names() == ["orders"]
    with pytest.raises(staticdb.InvalidError, match="deleted"):
        photos.get(name="a")
    with pytest.raises(staticdb.InvalidError, match="deleted"):
        photos.list()
    # The new one has nothing from the old one, and can have other keys.
    new = db.files("photos", id=("photo_id", int))
    assert new.get(photo_id=5) is None and [*new.list()] == []
    with pytest.raises(staticdb.InvalidError, match="deleted"):
        photos.put(b"photo", name="a")
    assert orders.get(user="user1", order_id=17) == Order("user1", 17, 50)
