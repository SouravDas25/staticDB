from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest

import staticdb
from staticdb import Database, Key, PartitionKey


@dataclass
class Order:
    user: PartitionKey[str]
    id: Key[str]
    price: int


@pytest.fixture
def db(tmp_path: Path) -> Iterator[Database]:
    with staticdb.open(tmp_path / "db") as db:
        yield db
