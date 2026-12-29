from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path
from threading import Thread

import pytest

import staticdb
from staticdb import Collection, Database


@dataclass
class Order:
    user: str
    order_id: int
    price: int


@pytest.fixture
def db(tmp_path: Path) -> Iterator[Database]:
    with staticdb.open(tmp_path / "db") as db:
        yield db


@pytest.fixture
def orders(db: Database) -> Collection[Order]:
    return db.collection("orders", Order, partition_key="user", id="order_id")


def in_threads(*all: Callable[[], None]) -> None:
    """Runs all of these at the same time. If one of them fails, so does the test."""
    problems = []

    def run(one: Callable[[], None]) -> None:
        try:
            one()
        except BaseException as error:
            problems.append(error)

    threads = [Thread(target=run, args=(one,)) for one in all]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    for problem in problems:
        raise problem
