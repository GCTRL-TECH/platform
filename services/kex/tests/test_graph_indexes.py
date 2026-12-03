"""The graph carries an index for the properties ingest and the hot read paths
look nodes up by.

A production graph of 176,000 nodes had none: every ``MERGE (n:Entity {uri: ...})``
and every lookup by name read all nodes with the label, about 90 ms each. An
ingest pays that once per entity and twice per relation.
"""

from unittest.mock import MagicMock, patch

from src import kg_builder
from src.kg_builder import GRAPH_INDEXES, KGBuilder, ensure_graph_indexes


def _driver():
    driver = MagicMock()
    session = driver.session.return_value.__enter__.return_value
    return driver, session


def _statements(session):
    return [c.args[0] for c in session.run.call_args_list]


def test_the_lookup_properties_are_covered():
    covered = {(label, prop) for _, label, prop in GRAPH_INDEXES}
    for pair in (("Entity", "uri"), ("Entity", "name"), ("Entity", "_owner"),
                 ("Entity", "_file"), ("Merged", "_compilation")):
        assert pair in covered
    # No query looks a node up by _source_job with a label (scoping goes through
    # the _source_jobs list, which no index serves), so it gets none.
    assert ("Entity", "_source_job") not in covered
    assert len({name for name, _, _ in GRAPH_INDEXES}) == len(GRAPH_INDEXES)


def test_every_index_is_created_idempotently():
    driver, session = _driver()
    assert ensure_graph_indexes(driver) == len(GRAPH_INDEXES)
    stmts = _statements(session)
    assert len(stmts) == len(GRAPH_INDEXES)
    for (name, label, prop), stmt in zip(GRAPH_INDEXES, stmts):
        assert stmt == f"CREATE INDEX {name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"


def test_no_uniqueness_constraint_is_created():
    # Merged nodes build their uri by concatenation; a constraint would fail on
    # a graph that already holds a duplicate, an index never does.
    driver, session = _driver()
    ensure_graph_indexes(driver)
    assert not any("CONSTRAINT" in s for s in _statements(session))


def test_one_failing_index_neither_raises_nor_stops_the_others():
    driver, session = _driver()
    session.run.side_effect = [RuntimeError("boom")] + [MagicMock()] * (len(GRAPH_INDEXES) - 1)
    assert ensure_graph_indexes(driver) == len(GRAPH_INDEXES) - 1


def test_an_unusable_driver_does_not_raise():
    driver = MagicMock()
    driver.session.side_effect = RuntimeError("down")
    assert ensure_graph_indexes(driver) == 0


def test_a_graph_that_comes_up_late_still_gets_its_indexes():
    # First connect: Neo4j not reachable yet. The driver must not be kept, or
    # every later call would skip connect() and the indexes would never exist.
    builder = KGBuilder()
    down, _ = _driver()
    down.verify_connectivity.side_effect = RuntimeError("bolt not up yet")
    up, session = _driver()
    with patch.object(kg_builder.GraphDatabase, "driver", side_effect=[down, up]):
        try:
            builder.connect()
        except RuntimeError:
            pass
        assert builder._driver is None
        down.close.assert_called_once()
        builder.connect()
    assert builder._driver is up
    assert len(_statements(session)) == len(GRAPH_INDEXES)


def test_connect_creates_the_indexes_once():
    builder = KGBuilder()
    driver, session = _driver()
    with patch.object(kg_builder.GraphDatabase, "driver", return_value=driver):
        builder.connect()
        builder.connect()
    assert len(_statements(session)) == len(GRAPH_INDEXES)
