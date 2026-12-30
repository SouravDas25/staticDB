"""Several changes that are saved together or not at all."""

import io
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest
from conftest import Order
from test_files import LARGE, Broken, Untouched

import staticdb
from staticdb import Collection, Database, Files, Transaction


@dataclass
class User:
    name: str
    count: int


@pytest.fixture
def users(db: Database) -> Collection[User]:
    return db.collection("users", User, id="name")


@pytest.fixture
def photos(db: Database) -> Files:
    return db.files("photos", partition_key="user", id="name")


def test_changes_are_saved_together(
    db: Database, orders: Collection[Order], users: Collection[User], photos: Files
) -> None:
    orders.put(Order("user1", 1, 1))
    orders.put(Order("user1", 2, 2))
    orders.put(Order("user1", 3, 3))
    users.put(User("user1", 3))
    photos.put(b"old", user="user1", name="old.jpg")
    before = [*orders.list()], [*users.list()], [*photos.list()]
    found = orders.get_with_version(user="user1", order_id=2)
    assert found

    def save() -> str:
        with db.transaction() as t:
            t.update(orders, user="user1", order_id=1, set={"price": 10})
            t.replace(orders, Order("user1", 2, 20), found[1])
            t.delete(orders, user="user1", order_id=3)
            t.insert(orders, Order("user1", 4, 4))
            t.put(orders, Order("user1", 5, 5))
            # The ID of a collection without partition keys counts as one.
            t.update(users, name="user1", set={"count": 4})
            t.insert(photos, io.BytesIO(LARGE), user="user1", name="beach.jpg")
            t.put(photos, b"new", user="user1", name="old.jpg")
            # There is none, and that is no error.
            t.delete(photos, user="user1", name="none.jpg")
            assert before == ([*orders.list()], [*users.list()], [*photos.list()])
            return "saved"

    assert save() == "saved"
    prices = {order.order_id: order.price for order in orders.list(user="user1")}
    assert prices == {1: 10, 2: 20, 4: 4, 5: 5}
    assert users.get(name="user1") == User("user1", 4)
    assert photos.get(user="user1", name="beach.jpg") == LARGE
    assert photos.get(user="user1", name="old.jpg") == b"new"
    # Everything can be repeated, but not what is based on something old.
    with pytest.raises(staticdb.ExistsError):
        save()
    with db.transaction():
        pass


ERRORS = [ValueError("mine"), StopIteration("mine"), KeyboardInterrupt("mine"), staticdb.ChangedError("mine")]


@pytest.mark.parametrize("error", ERRORS, ids=lambda error: type(error).__name__)
def test_after_an_exception_nothing_is_saved(
    db: Database, orders: Collection[Order], photos: Files, error: BaseException
) -> None:
    kept: list[Transaction] = []
    with pytest.raises(type(error)) as caught:
        with db.transaction() as t:
            kept.append(t)
            t.put(orders, Order("user1", 1, 1))
            t.put(photos, io.BytesIO(LARGE), user="user1", name="beach.jpg")
            raise error
    assert caught.value is error
    assert not [*orders.list()] and not [*photos.list()]
    assert db.stores()[0].large_values == 0
    assert_ended(kept[0], orders, photos)


def assert_ended(t: Transaction, orders: Collection[Order], photos: Files) -> None:
    orders.put(Order("user9", 1, 1))
    found = orders.get_with_version(user="user9", order_id=1)
    assert found
    calls: list[Any] = [
        lambda: t.insert(orders, Order("user9", 2, 2)),
        lambda: t.put(orders, Order("user9", 1, 2)),
        lambda: t.replace(orders, Order("user9", 1, 2), found[1]),
        lambda: t.update(orders, user="user9", order_id=1, set={"price": 2}),
        lambda: t.delete(orders, user="user9", order_id=1),
        lambda: t.insert(photos, b"photo", user="user9", name="a"),
        lambda: t.insert(photos, Untouched(LARGE), user="user9", name="a"),
        lambda: t.put(photos, Untouched(LARGE), user="user9", name="a"),
        lambda: t.delete(photos, user="user9", name="a"),
    ]
    for call in calls:
        with pytest.raises(staticdb.InvalidError, match="the transaction has ended"):
            call()
    assert [*orders.list(user="user9")] == [Order("user9", 1, 1)] and [*photos.list(user="user9")] == []


def test_a_transaction_works_only_in_its_block(db: Database, orders: Collection[Order], photos: Files) -> None:
    with db.transaction() as t:
        t.put(orders, Order("user1", 1, 1))
    assert_ended(t, orders, photos)
    # Also if saving failed.
    with pytest.raises(staticdb.ExistsError), db.transaction() as t:
        t.insert(orders, Order("user1", 1, 1))
    assert_ended(t, orders, photos)
    # Without `with`, it cannot be used by mistake.
    outside: Any = db.transaction()
    with pytest.raises(AttributeError):
        outside.put(orders, Order("user1", 2, 2))
    with outside as t:
        t.put(orders, Order("user1", 2, 2))
        with pytest.raises((RuntimeError, AttributeError)), outside:
            pass
    assert orders.get(user="user1", order_id=2) == Order("user1", 2, 2)
    with pytest.raises((RuntimeError, AttributeError)), outside:
        pass


def test_a_thread_that_is_too_late_gets_an_error(db: Database, photos: Files) -> None:
    has_begun, can_end = threading.Event(), threading.Event()
    problems = []

    class Slow(io.BytesIO):
        def read(self, size: int | None = -1) -> bytes:
            has_begun.set()
            can_end.wait()
            return super().read(size)

    def upload(t: Transaction) -> None:
        try:
            t.put(photos, Slow(LARGE), user="user1", name="late")
        except staticdb.InvalidError as error:
            problems.append(str(error))

    with db.transaction() as t:
        thread = threading.Thread(target=upload, args=(t,))
        thread.start()
        has_begun.wait()
        # Others can use it meanwhile.
        t.put(photos, b"photo", user="user1", name="here")
    can_end.set()
    thread.join()
    assert problems == ["the transaction has ended, so nothing can be changed in it"]
    assert [*photos.list()] == [{"user": "user1", "name": "here", "size": 5}]
    assert db.stores()[0].large_values == 0


def test_an_object_can_be_changed_only_once(db: Database, orders: Collection[Order], photos: Files) -> None:
    """The second change would not see the first one. The first one counts."""
    orders.put(Order("user1", 1, 1))
    found = orders.get_with_version(user="user1", order_id=1)
    assert found
    photos.put(b"old", user="user1", name="a")
    with db.transaction() as t:
        t.update(orders, user="user1", order_id=1, set={"price": 2})
        t.delete(photos, user="user1", name="a")
        seconds: list[Any] = [
            lambda: t.put(orders, Order("user1", 1, 3)),
            lambda: t.insert(orders, Order("user1", 1, 3)),
            lambda: t.update(orders, user="user1", order_id=1, set={"price": 3}),
            lambda: t.replace(orders, Order("user1", 1, 3), found[1]),
            lambda: t.delete(orders, user="user1", order_id=1),
            lambda: t.put(photos, b"new", user="user1", name="a"),
            lambda: t.insert(photos, b"new", user="user1", name="a"),
            lambda: t.put(photos, Untouched(LARGE), user="user1", name="a"),
            lambda: t.insert(photos, Untouched(LARGE), user="user1", name="a"),
            lambda: t.delete(photos, user="user1", name="a"),
        ]
        for second in seconds:
            with pytest.raises(staticdb.InvalidError, match="only once"):
                second()
    assert [*orders.list()] == [Order("user1", 1, 2)] and [*photos.list()] == []


def test_all_changes_need_the_same_partition_key(
    db: Database, orders: Collection[Order], users: Collection[User], photos: Files
) -> None:
    with db.transaction() as t:
        t.put(orders, Order("user1", 1, 1))
        others: list[Any] = [
            lambda: t.put(orders, Order("user2", 1, 1)),
            lambda: t.insert(users, User("user2", 1)),
            lambda: t.put(photos, b"photo", user="user2", name="a"),
            lambda: t.put(photos, Untouched(LARGE), user="user2", name="a"),
            lambda: t.insert(photos, Untouched(LARGE), user="user2", name="a"),
            lambda: t.delete(orders, user="user2", order_id=1),
        ]
        for other in others:
            with pytest.raises(staticdb.InvalidError, match="same partition key"):
                other()
    assert [*orders.list()] == [Order("user1", 1, 1)] and not [*users.list()] and not [*photos.list()]


def test_a_file_that_cannot_be_read(db: Database, orders: Collection[Order], photos: Files) -> None:
    with pytest.raises(ConnectionResetError, match="the client is gone"), db.transaction() as t:
        t.put(orders, Order("user1", 1, 1))
        t.insert(photos, Broken(LARGE), user="user1", name="a")
    assert not [*orders.list()] and not [*photos.list()]
    # If the program goes on without the file, everything else is saved.
    with db.transaction() as t:
        t.put(orders, Order("user1", 1, 1))
        with pytest.raises(ConnectionResetError):
            t.insert(photos, Broken(LARGE), user="user1", name="a")
        t.insert(photos, b"photo", user="user1", name="a")
    assert [*orders.list()] == [Order("user1", 1, 1)]
    assert photos.get(user="user1", name="a") == b"photo" and db.stores()[0].large_values == 0


def test_if_somebody_was_faster_nothing_is_saved(
    db: Database, orders: Collection[Order], users: Collection[User], photos: Files
) -> None:
    orders.put(Order("user1", 1, 1))
    users.put(User("user1", 1))
    found = orders.get_with_version(user="user1", order_id=1)
    assert found
    changes: list[tuple[type[Exception], Any, Any]] = [
        (
            staticdb.ChangedError,
            lambda t: t.update(orders, user="user1", order_id=1, set={"price": 5}),
            lambda: orders.put(Order("user1", 1, 2)),
        ),
        (
            staticdb.ChangedError,
            lambda t: t.update(users, name="user1", set={"count": 5}),
            lambda: users.delete(name="user1"),
        ),
        (staticdb.ChangedError, lambda t: t.replace(orders, Order("user1", 1, 5), found[1]), lambda: None),
        (
            staticdb.ExistsError,
            lambda t: t.insert(orders, Order("user1", 2, 5)),
            lambda: orders.insert(Order("user1", 2, 2)),
        ),
        (
            staticdb.ExistsError,
            lambda t: t.insert(photos, io.BytesIO(LARGE), user="user1", name="a"),
            lambda: photos.insert(b"faster", user="user1", name="a"),
        ),
    ]
    for error, change, faster in changes:
        reached_end = False
        with pytest.raises(error), db.transaction() as t:
            t.put(orders, Order("user1", 9, 9))
            change(t)
            faster()
            reached_end = True
        assert reached_end
    assert [*orders.list()] == [Order("user1", 1, 2), Order("user1", 2, 2)] and [*users.list()] == []
    assert [*photos.list()] == [{"user": "user1", "name": "a", "size": 6}]


def test_a_change_that_does_not_fit_leaves_no_check_behind(
    db: Database, orders: Collection[Order], photos: Files
) -> None:
    for order_id in 1, 2, 3:
        orders.insert(Order("user1", order_id, 1))
    found = orders.get_with_version(user="user1", order_id=2)
    assert found
    with db.transaction() as t:
        size, count = 200_000, 0
        while size:
            try:
                t.put(photos, bytes(size), user="user1", name=str(count))
                count += 1
            except staticdb.TooLargeError:
                size //= 2
        refused: list[Any] = [
            lambda: t.insert(orders, Order("user1", 1, 5)),
            lambda: t.replace(orders, Order("user1", 2, 5), found[1]),
            lambda: t.update(orders, user="user1", order_id=3, set={"price": 5}),
            lambda: t.insert(photos, b"mine", user="user1", name="a.jpg"),
            lambda: t.insert(photos, io.BytesIO(b"mine"), user="user1", name="b.jpg"),
        ]
        for change in refused:
            with pytest.raises(staticdb.TooLargeError):
                change()
        # What others do with these does not matter.
        for order_id in 2, 3:
            orders.put(Order("user1", order_id, 2))
        for name in "a.jpg", "b.jpg":
            photos.insert(b"first", user="user1", name=name)
    assert [order.price for order in orders.list(user="user1")] == [1, 2, 2]
    assert photos.get(user="user1", name="a.jpg") == photos.get(user="user1", name="b.jpg") == b"first"
    assert len([*photos.list()]) == count + 2


def test_what_is_noticed_right_away(db: Database, orders: Collection[Order], photos: Files) -> None:
    photos.put(b"old", user="user1", name="a")
    with db.transaction() as t:
        with pytest.raises(staticdb.NotFoundError):
            t.update(orders, user="user1", order_id=1, set={"price": 5})
        with pytest.raises(staticdb.ExistsError):
            t.insert(photos, Untouched(LARGE), user="user1", name="a")
        # So the program can do something else instead.
        t.insert(orders, Order("user1", 1, 5))
        t.put(photos, b"new", user="user1", name="a")
    assert [*orders.list()] == [Order("user1", 1, 5)] and photos.get(user="user1", name="a") == b"new"


def test_collections_of_another_database(db: Database, orders: Collection[Order], tmp_path: Path) -> None:
    with staticdb.open(tmp_path / "other") as other:
        there = other.collection("orders", Order, partition_key="user", id="order_id")
        with pytest.raises(staticdb.InvalidError, match="another database"), db.transaction() as t:
            t.put(orders, Order("user1", 1, 1))
            t.put(there, Order("user1", 2, 2))
        assert [*orders.list()] == [*there.list()] == []
