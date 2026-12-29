"""Many threads change the same few objects, and no change gets lost."""

import random
from collections import Counter
from dataclasses import dataclass
from functools import partial

from conftest import Order, in_threads

import staticdb
from staticdb import Collection, Database

THREADS = 8


@dataclass
class Shared:
    id: int
    count: int = 0
    a: int = 0
    b: int = 0
    c: int = 0


def test_changes_of_the_same_object_add_up(db: Database) -> None:
    """Some threads raise a number that depends on the old one, and others each have a field of their own."""
    shared = db.collection("shared", Shared, id="id")
    for id in range(2):
        shared.insert(Shared(id))

    def count() -> None:
        for number in range(50):
            while found := shared.get_with_version(id=number % 2):
                one, version = found
                one.count += 1
                try:
                    shared.replace(one, version)
                    break
                except staticdb.ChangedError:
                    pass

    def update(field: str) -> None:
        for number in range(1, 101):
            shared.update(id=number % 2, set={field: number})
            # Nobody else changes it.
            one = shared.get(id=number % 2)
            assert one and getattr(one, field) == number

    in_threads(count, count, count, count, *(partial(update, field) for field in "abc"))
    assert shared.get(id=0) == Shared(0, 100, 100, 100, 100)
    assert shared.get(id=1) == Shared(1, 100, 99, 99, 99)


def test_every_insert_and_delete_is_told_the_truth(db: Database, orders: Collection[Order]) -> None:
    """Each object is deleted exactly as often as it was inserted, or once less if it is still there. An update
    never brings it back."""
    balance, updated = Counter[int](), Counter[bool]()

    def work(seed: int) -> None:
        chance, own = random.Random(seed), Counter[int]()
        for _ in range(150):
            order_id = chance.randrange(3)
            what = chance.randrange(3)
            if what == 0:
                try:
                    orders.insert(Order("user1", order_id, seed))
                    own[order_id] += 1
                except staticdb.ExistsError:
                    pass
            elif what == 1:
                own[order_id] -= orders.delete(user="user1", order_id=order_id)
            else:
                try:
                    orders.update(user="user1", order_id=order_id, set={"price": -seed})
                    updated[True] += 1
                except staticdb.NotFoundError:
                    updated[False] += 1
        for order_id, count in own.items():
            totals[seed][order_id] = count

    totals: list[Counter[int]] = [Counter() for _ in range(THREADS)]
    in_threads(*(partial(work, seed) for seed in range(THREADS)))
    for total in totals:
        balance.update(total)
    there = Counter(order.order_id for order in orders.list(user="user1"))
    assert all(balance[order_id] == there[order_id] for order_id in range(3)), (balance, there)
    assert updated[True] > 20 and updated[False] > 20


@dataclass
class User:
    name: str
    orders: int
    total: int


def test_transactions_that_are_tried_again(db: Database, orders: Collection[Order]) -> None:
    """Each order gets the next number of its user. Two collections always fit together."""
    users = db.collection("users", User, id="name")
    names = ["user1", "user2"]
    for name in names:
        users.insert(User(name, 0, 0))
    failed = Counter[str]()

    def order(price: int) -> None:
        for number in range(40):
            name = names[number % 2]
            while found := users.get(name=name):
                try:
                    with db.transaction() as t:
                        # It can be a newer one than `found`. Then the order is there already.
                        t.update(users, name=name, set={"orders": found.orders + 1, "total": found.total + price})
                        t.insert(orders, Order(name, found.orders, price))
                    break
                except (staticdb.ChangedError, staticdb.ExistsError) as error:
                    failed[type(error).__name__] += 1

    in_threads(*(partial(order, price) for price in range(1, THREADS + 1)))
    for name in names:
        all = [*orders.list(user=name)]
        assert [one.order_id for one in all] == [*range(20 * THREADS)]
        total = sum(one.price for one in all)
        assert total == 20 * sum(range(1, THREADS + 1))
        assert users.get(name=name) == User(name, len(all), total)
    assert failed["ChangedError"] + failed["ExistsError"] > 0
