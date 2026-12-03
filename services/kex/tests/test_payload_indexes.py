"""The vector collection carries an index for every payload field a search
filters on by exact value.

Without one, Qdrant answers a selective filter (one knowledge base among many,
one kind of chunk) by walking the vector graph and checking candidate after
candidate. Measured on a 230,000-point collection: a search scoped to a small
knowledge base took 1014 ms without the index on ``job_id`` and 1 ms with it;
the lessons sweep (filter on ``kind``) took 1078 ms per query, then 1 ms.
"""

from unittest.mock import MagicMock, patch

from src.vector_store import PAYLOAD_INDEXES, VectorStore, ensure_payload_indexes


def _client(existing=()):
    client = MagicMock()
    client.get_collection.return_value.payload_schema = {f: object() for f in existing}
    return client


def _created(client):
    return [c.kwargs["field_name"] for c in client.create_payload_index.call_args_list]


def test_the_fields_searches_filter_on_are_indexed_as_keywords():
    fields = dict(PAYLOAD_INDEXES)
    for field in ("job_id", "user_id", "kind", "compilation_id", "source_document_id"):
        assert fields[field] == "keyword"
    # min_rank is filtered by range and stays without an index on purpose: an
    # integer index would skip points whose rank was ever stored as a float.
    assert "min_rank" not in fields


def test_a_collection_without_indexes_gets_all_of_them_without_waiting():
    client = _client()
    assert ensure_payload_indexes(client, "c") == len(PAYLOAD_INDEXES)
    assert _created(client) == [f for f, _ in PAYLOAD_INDEXES]
    for call in client.create_payload_index.call_args_list:
        assert call.kwargs["collection_name"] == "c" and call.kwargs["wait"] is False


def test_existing_indexes_are_left_alone():
    client = _client(existing=("job_id", "kind"))
    ensure_payload_indexes(client, "c")
    assert "job_id" not in _created(client) and "kind" not in _created(client)
    assert "user_id" in _created(client)


def test_one_failing_index_neither_raises_nor_stops_the_others():
    client = _client()
    client.create_payload_index.side_effect = [RuntimeError("boom")] + [None] * (len(PAYLOAD_INDEXES) - 1)
    assert ensure_payload_indexes(client, "c") == len(PAYLOAD_INDEXES) - 1


def test_an_unreadable_collection_does_not_raise():
    client = MagicMock()
    client.get_collection.side_effect = RuntimeError("down")
    assert ensure_payload_indexes(client, "c") == len(PAYLOAD_INDEXES)


def _store(exists):
    vs = VectorStore(qdrant_url="http://qdrant:6333", collection="c", pg_url="postgres://x")
    fake = _client()
    fake.collection_exists.return_value = exists
    with patch("src.vector_store.QdrantClient", return_value=fake):
        vs._get_qdrant()
        vs._get_qdrant()
    return fake


def test_an_existing_collection_is_indexed_once_per_process():
    fake = _store(exists=True)
    assert _created(fake) == [f for f, _ in PAYLOAD_INDEXES]


def test_a_new_collection_is_indexed_right_after_it_is_created():
    fake = _store(exists=False)
    fake.create_collection.assert_called_once()
    assert _created(fake) == [f for f, _ in PAYLOAD_INDEXES]


def test_the_reindex_worker_indexes_the_collection_it_creates():
    from src import reindex_worker
    client = _client()
    with patch.object(reindex_worker, "_get_collection_dim", return_value=None):
        reindex_worker._ensure_collection(client, "c", 768)
    assert _created(client) == [f for f, _ in PAYLOAD_INDEXES]
