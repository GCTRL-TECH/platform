"""
Knowledge Graph Builder for KEX Service
Writes NER entities and relations to Neo4j using transactional Cypher.
Enforces classification and ownership properties for access control.
"""

import logging
import re
from typing import Optional

from neo4j import GraphDatabase, Driver

from . import config
from .netutil import redact_url
from .classification import make_label, encode_label

logger = logging.getLogger(__name__)


def _make_uri(name: str, entity_type: str, user_id: str = "") -> str:
    """Generate a stable URI for a node from its name and Wikidata type.

    Scoped to the user so each user has their own copy of "Microsoft", "Steve
    Jobs", etc. Without this, the FIRST user to extract a given entity owns
    it forever — subsequent users' extractions just bump the existing node's
    `_source_job` but the node count for *their* graph stays at 0.
    """
    slug = re.sub(r"[^a-z0-9]+", "_", name.lower()).strip("_")
    if user_id:
        # 12 chars of the UUID is plenty for collision-resistance per-user.
        scope = user_id.replace("-", "")[:12]
        return f"databorg:{scope}/{entity_type}/{slug}"
    return f"databorg:{entity_type}/{slug}"


# Node/relationship properties the builder owns itself: identity, ownership,
# classification provenance, timestamps. `n += $props` / `r += $props` runs AFTER the
# ON CREATE / ON MATCH SET blocks, so a caller-supplied prop of the same name silently
# overwrites the graph's own bookkeeping - a code symbol carrying a `name` or `_owner`
# prop would re-home its own node. Stripped before every write.
_RESERVED_PROP_KEYS = frozenset({
    "uri", "name", "_owner", "_source_job", "_source_jobs", "_min_rank",
    "_classification", "_class_labels", "_label_ranks", "_class_conflict", "created_at",
})


def _safe_props(props):
    """Caller-supplied `props` minus the keys the builder writes itself."""
    if not props:
        return {}
    return {k: v for k, v in props.items() if k not in _RESERVED_PROP_KEYS}


def _scoped_name(entity):
    """The name a node's uri is derived from.

    Normally the surface form itself. An entity may carry `uri_scope` to namespace
    that derivation - the Codebase KB sets it to the repo name, because a symbol's
    identity is `repo::path::qualname` (spec section 4): without it, two repos of the
    SAME user indexed into two different CODE KBs collide on every shared path
    (`src/index.ts`, `README.md`, `main.py`) and silently share one node. The node's
    `name` property stays UNSCOPED - the read tools match by name inside a job scope.
    """
    name = (entity.get("text") or "").strip()
    scope = entity.get("uri_scope")
    return f"{scope}::{name}" if scope else name


def entity_uri(user_id: str, coarse_type: str, name: str) -> str:
    """Public, pure wrapper around the internal URI derivation (`_make_uri`).

    Exists so callers OUTSIDE `build_graph` — main.py's per-mention annotation
    step and the `backfill_mentions` script (P2a — grounded nodes) — can compute
    the EXACT SAME uri kg_builder writes at graph-build time, without
    duplicating the slug algorithm. Pure: no I/O, same inputs -> same uri.
    """
    return _make_uri(name, coarse_type, user_id)


def _safe_rel_type(relation_type: str) -> str:
    """
    Convert an arbitrary relation label to a valid Neo4j relationship type.
    Neo4j relationship types must match [A-Z][A-Z0-9_]*.
    """
    upper = relation_type.upper()
    safe = re.sub(r"[^A-Z0-9]+", "_", upper).strip("_")
    if not safe:
        safe = "RELATED_TO"
    # Must start with a letter
    if safe[0].isdigit():
        safe = "REL_" + safe
    return safe


# Indexes for the properties nodes are looked up by with a label in the
# pattern: (name, label, property).
# The graph had none, so every `MERGE (n:Entity {uri: ...})` and every lookup by
# name read all nodes with the label (about 90 ms each on 176,000 nodes): once
# per extracted entity and twice per relation on ingest. Plain indexes, not
# uniqueness constraints: merged nodes build their uri by concatenation, and a
# constraint fails on a graph that already holds a duplicate.
GRAPH_INDEXES = (
    ("gctrl_entity_uri", "Entity", "uri"),
    ("gctrl_entity_name", "Entity", "name"),
    ("gctrl_entity_owner", "Entity", "_owner"),
    ("gctrl_entity_file", "Entity", "_file"),
    ("gctrl_merged_compilation", "Merged", "_compilation"),
)


def ensure_graph_indexes(driver):
    """Create the indexes the graph does not have yet (``IF NOT EXISTS``).

    Never raises: the graph works without them, only slower. Neo4j populates an
    index in the background (a few seconds on 176,000 nodes) and keeps serving.
    Returns how many statements went through."""
    done = 0
    try:
        with driver.session() as session:
            for name, label, prop in GRAPH_INDEXES:
                try:
                    # consume(): an error surfaces here, under this index's name,
                    # not inside the next statement.
                    session.run(f"CREATE INDEX {name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})").consume()
                    done += 1
                except Exception as exc:  # noqa: BLE001
                    logger.warning(f"KGBuilder: index {name} failed: {redact_url(exc)}")
    except Exception as exc:  # noqa: BLE001
        logger.warning(f"KGBuilder: could not ensure graph indexes: {redact_url(exc)}")
    return done


class KGBuilder:
    """Writes entities and relations to Neo4j as a knowledge graph."""

    def __init__(self) -> None:
        self._driver: Optional[Driver] = None

    def connect(self) -> None:
        """Open Neo4j driver connection."""
        if self._driver is None:
            driver = GraphDatabase.driver(
                config.NEO4J_URI,
                auth=(config.NEO4J_USER, config.NEO4J_PASSWORD),
            )
            # Verify connectivity immediately. Keep the driver only once this
            # passed: a driver kept after a failed check made every later call
            # skip connect(), so a graph that came up after this worker never
            # got its indexes (and /health reported it as connected).
            try:
                driver.verify_connectivity()
            except Exception:
                driver.close()
                raise
            self._driver = driver
            logger.info(f"Connected to Neo4j at {redact_url(config.NEO4J_URI)}")
            ensure_graph_indexes(self._driver)

    def close(self) -> None:
        """Close the driver and release connections."""
        if self._driver:
            self._driver.close()
            self._driver = None
            logger.info("Neo4j driver closed")

    @property
    def is_connected(self) -> bool:
        return self._driver is not None

    def build_graph(
        self,
        job_id: str,
        user_id: str,
        entities: list[dict],
        relations: list[dict],
        classification: Optional[dict] = None,
        origin: Optional[str] = None,
        source_document_id: Optional[str] = None,
        source_modified_at_ms: Optional[int] = None,
    ) -> dict:
        """
        Write entities and relations to Neo4j.

        Each entity node / relation carries its classification provenance:
          - uri             : stable identifier (nodes)
          - name/type/label : entity surface form + Wikidata type + human label
          - _classification : level name (legacy display marker)
          - _class_labels   : list of JSON-encoded provenance labels
          - _label_ranks    : parallel list of label ranks (dedup + conflict key)
          - _min_rank       : most-permissive rank — the value reads filter on
          - _class_conflict : true once ≥2 distinct ranks are present
          - _owner          : user_id
          - _source_job     : job_id of the LATEST contributor (display / lineage)
          - _source_jobs    : every job that contributed to this node (authoritative
                              for scoping and deletion — a node is only garbage once
                              this list is empty)
          - _origin         : file name or short text-preview the entity came from
                              (provenance signal the A2 dossier layer cites)

        `classification` is the resolved {id, name, rank} for this ingest; when
        omitted it defaults to PUBLIC (rank 0).

        `origin` is an optional human-readable provenance signal (the source file
        name, note path, or a short text preview) recorded on every node so a
        dossier can cite where a fact came from.

        `source_document_id` / `source_modified_at_ms` (P2b) are the stable
        source_documents identity + the source-side modified time (epoch ms,
        same unit as `asserted_at`), recorded on every relation edge as
        `_source_doc` / `_source_doc_modified_at` so a later phase can rank
        fact authority by source recency. Both optional; absent behaves
        exactly as before this feature existed.

        Returns:
          { entities_created, relations_created, nodes_total, graph_uris }
          `graph_uris` (P2a) is every entity uri actually written to the graph by
          THIS call (post-pruning) — the set main.py checks each mention's uri
          against to decide "grounded" vs "pruned".
        """
        if not self._driver:
            self.connect()

        resolved = classification or {"id": None, "name": "PUBLIC", "rank": 0}
        label = make_label(resolved, job_id, user_id)
        label_json = encode_label(label)
        rank = int(resolved.get("rank", 0))
        level_name = resolved.get("name", "PUBLIC")

        # "Remember" corrections: load the triples this user has explicitly marked
        # as false (knowledge_corrections, action='delete') so we never re-introduce
        # a relationship they already corrected. Keyed by (head, sanitised_rel, tail).
        corrected = self._load_corrected_triples(user_id)

        # GRAPH PRUNING — keep the graph meaningful: GLiNER over-extracts (emotions,
        # generic nouns, fragments), and writing each as a node yields thousands of
        # orphans. Write a NON-core entity as a graph node only if it participates in a
        # relation; core named entities (person/org/location/work) stay even if isolated.
        # GRAPH-ONLY: entities still go to the vector store in the pipeline, so retrieval
        # is unaffected — this just stops orphan concepts from polluting the graph.
        graph_entities = entities
        if getattr(config, "GRAPH_PRUNE_ISOLATED", False):
            related: set = set()
            for rel in relations:
                h = str(rel.get("head", "")).strip().lower()
                t = str(rel.get("tail", "")).strip().lower()
                if h:
                    related.add(h)
                if t:
                    related.add(t)
            keep_types = getattr(config, "GRAPH_KEEP_TYPES",
                                 {"person", "organization", "location", "work"})
            graph_entities = []
            for ent in entities:
                nm = (ent.get("text") or "").strip()
                if not nm:
                    continue
                ctype = (ent.get("coarse_type") or ent.get("type") or "other").lower()
                if nm.lower() in related or ctype in keep_types:
                    graph_entities.append(ent)
            pruned = len(entities) - len(graph_entities)
            if pruned:
                logger.info("KGBuilder: pruned %d isolated non-core entities from the graph "
                            "(kept %d; still searchable in vectors)", pruned, len(graph_entities))

        # Build a stable surface-name -> uri map ONCE, from the (already
        # type-consolidated) entity list. Relations are matched by this uri so
        # the write can never cartesian-fan-out over same-named duplicate nodes.
        name_to_uri: dict[str, str] = {}
        for ent in graph_entities:
            name = (ent.get("text") or "").strip()
            if not name:
                continue
            etype = ent.get("type") or ent.get("coarse_type") or "other"
            # First mention wins; types are consolidated so this is stable.
            # `_scoped_name` applies the entity's optional `uri_scope` so relations
            # resolve to the SAME uri `_write_entities` writes.
            name_to_uri.setdefault(name.lower(), _make_uri(_scoped_name(ent), etype, user_id))

        with self._driver.session() as session:
            entities_created = session.execute_write(
                self._write_entities, job_id, user_id, graph_entities,
                label_json, rank, level_name, origin,
            )
            relations_created = session.execute_write(
                self._write_relations, job_id, relations,
                label_json, rank, level_name, user_id, corrected, name_to_uri,
                source_document_id, source_modified_at_ms,
            )
            nodes_total = session.execute_read(self._count_nodes)

        # P3 — fact-conflict detection (write-time). The relation MERGE above
        # dedups by the FULL triple, so a conflicting fact (same head+rel,
        # different tail) lands as a SEPARATE sibling edge — detect those for
        # the functional relations registered in relation_registry and rank
        # them by recency authority. Failure-safe by contract: any error here
        # logs and NEVER fails the extraction job (detect_for_job catches
        # everything; the belt-and-braces try covers session creation too).
        try:
            from . import conflicts as _conflicts
            with self._driver.session() as session:
                found = _conflicts.detect_for_job(
                    session, config.PG_URL, user_id, relations, name_to_uri,
                )
            if found:
                logger.info(f"KGBuilder: {found} fact conflict(s) detected for job {job_id}")
        except Exception as exc:  # noqa: BLE001 — never fail the job
            logger.warning(f"KGBuilder: fact-conflict detection skipped: {exc}")

        return {
            "entities_created": entities_created,
            "relations_created": relations_created,
            "nodes_total": nodes_total,
            # P2a — grounded nodes: every uri actually written to the graph THIS
            # call (i.e. survived pruning). main.py intersects each mention's
            # computed uri against this set to decide uri-vs-pruned per mention.
            "graph_uris": sorted(set(name_to_uri.values())),
        }

    # ── Codebase KB: per-file purge ───────────────────────────────────────────
    def purge_code_file_edges(self, owner, repo, paths):
        """Delete every relationship OWNED by one of `paths` (r._file) in `repo`.
        Called BEFORE re-writing changed files so stale CALLS/IMPORTS/CONTAINS
        vanish; incoming edges from OTHER files are untouched. Returns count."""
        if not paths:
            return 0
        if not self._driver:
            self.connect()
        with self._driver.session() as session:
            return session.execute_write(self._purge_file_edges_tx, owner, repo, list(paths))

    @staticmethod
    def _purge_file_edges_tx(tx, owner, repo, paths):
        rec = tx.run(
            """
            MATCH ()-[r]->()
            WHERE r._owner = $owner AND r._repo = $repo AND r._file IN $paths
            DELETE r
            RETURN count(*) AS deleted
            """,
            owner=owner, repo=repo, paths=paths,
        ).single()
        return int(rec["deleted"]) if rec else 0

    def purge_code_symbols(self, owner, repo, path, keep_uris):
        """Delete the code symbols of `path` whose uri is NOT in `keep_uris`
        (set-difference after a re-parse). Empty keep_uris = the file was removed.
        DETACH: a symbol that no longer exists takes its dangling edges with it."""
        if not self._driver:
            self.connect()
        with self._driver.session() as session:
            return session.execute_write(self._purge_symbols_tx, owner, repo, path, list(keep_uris))

    #: Safety valve on one purge transaction. Hitting it exactly means MORE stale
    #: symbols were left behind - logged, because silently under-purging looks
    #: identical to a clean run from the outside.
    PURGE_SYMBOL_LIMIT = 5000

    @staticmethod
    def _purge_symbols_tx(tx, owner, repo, path, keep):
        limit = KGBuilder.PURGE_SYMBOL_LIMIT
        rec = tx.run(
            f"""
            MATCH (n:Entity)
            WHERE n._owner = $owner AND n._repo = $repo AND n._file = $path
              AND NOT n.uri IN $keep
            WITH n LIMIT {limit}
            DETACH DELETE n
            RETURN count(*) AS deleted
            """,
            owner=owner, repo=repo, path=path, keep=keep,
        ).single()
        deleted = int(rec["deleted"]) if rec else 0
        if deleted >= limit:
            logger.warning(
                "KGBuilder: purge_code_symbols hit the %d-node limit for %s:%s - "
                "stale symbols remain, re-run the index to clear them", limit, repo, path,
            )
        return deleted

    @staticmethod
    def _load_corrected_triples(user_id: str) -> set:
        """Return the set of (head, sanitised_rel_type, tail) the user has marked
        as false via knowledge_corrections (action='delete', element_kind='edge').

        These are skipped on every (re-)extraction so a corrected falsehood never
        comes back. Postgres unavailability degrades gracefully to "no skips".
        """
        triples: set = set()
        try:
            import psycopg2
            conn = psycopg2.connect(config.PG_URL, connect_timeout=5)
            try:
                with conn.cursor() as cur:
                    cur.execute(
                        """
                        SELECT head, rel_type, tail FROM knowledge_corrections
                         WHERE user_id = %s AND action = 'delete'
                           AND element_kind = 'edge' AND rel_type IS NOT NULL
                        """,
                        (user_id,),
                    )
                    for head, rel_type, tail in cur.fetchall():
                        if head and rel_type and tail:
                            triples.add((head.strip(), _safe_rel_type(rel_type), tail.strip()))
            finally:
                conn.close()
        except Exception as exc:  # noqa: BLE001 — non-fatal, just means no skips
            logger.warning(f"KGBuilder: could not load corrections for {user_id}: {exc}")
        return triples

    # ── transaction functions ─────────────────────────────────────────

    @staticmethod
    def _write_entities(
        tx,
        job_id: str,
        user_id: str,
        entities: list[dict],
        label_json: str,
        rank: int,
        level_name: str,
        origin: Optional[str] = None,
    ) -> int:
        """MERGE entity nodes; return count of newly created nodes.

        ON MATCH unions the new classification label only when its rank is not
        already present (dedup by rank), recomputes the most-permissive
        `_min_rank`, and flags a conflict once ≥2 distinct ranks coexist.
        """
        created = 0
        for ent in entities:
            name = ent.get("text", "").strip()
            # `type` is now the STABLE, human-readable coarse bucket (set by the
            # NER consolidation pass), NOT a noisy fine QID. Keying the uri on it
            # means every mention of the same name -> the same uri -> one node.
            entity_type = ent.get("type") or ent.get("coarse_type") or "other"
            human_label = ent.get("label", "entity")
            coarse_type = ent.get("coarse_type") or entity_type
            # Precise Wikidata QID retained as secondary metadata only.
            fine_qid = ent.get("fine_qid", "Q35120")

            if not name:
                continue

            # `uri_scope` (Codebase KB: the repo name) namespaces the uri only; the
            # node's `name` property stays the plain surface form.
            uri = _make_uri(_scoped_name(ent), entity_type, user_id)

            result = tx.run(
                """
                MERGE (n:Entity {uri: $uri})
                ON CREATE SET
                    n.name            = $name,
                    n.type            = $type,
                    n.coarse_type     = $coarse_type,
                    n.fine_qid        = $fine_qid,
                    n.label           = $label,
                    n._classification = $level_name,
                    n._class_labels   = [$label_json],
                    n._label_ranks    = [$rank],
                    n._min_rank       = $rank,
                    n._class_conflict = false,
                    n._owner          = $owner,
                    n._source_job     = $job_id,
                    n._source_jobs    = [$job_id],
                    n._origin         = $origin,
                    n.created_at      = timestamp(),
                    n += $props
                ON MATCH SET
                    // `_source_jobs` MUST be updated before `_source_job`: Cypher applies
                    // SET items in order, so reading `n._source_job` after overwriting it
                    // would fold the new job in twice and lose the previous contributor.
                    // The inner CASE is the legacy fallback for nodes written before
                    // `_source_jobs` existed (migration 075 backfills them, this covers
                    // the window before it has run).
                    n._source_jobs = CASE
                        WHEN $job_id IN coalesce(n._source_jobs,
                                 CASE WHEN n._source_job IS NULL THEN [] ELSE [n._source_job] END)
                        THEN coalesce(n._source_jobs, [n._source_job])
                        ELSE coalesce(n._source_jobs,
                                 CASE WHEN n._source_job IS NULL THEN [] ELSE [n._source_job] END)
                             + [$job_id] END,
                    n._source_job  = $job_id,
                    n._origin      = coalesce($origin, n._origin),
                    n.coarse_type  = coalesce(n.coarse_type, $coarse_type),
                    n._class_labels = CASE WHEN $rank IN coalesce(n._label_ranks, [])
                                           THEN coalesce(n._class_labels, [$label_json])
                                           ELSE coalesce(n._class_labels, []) + [$label_json] END,
                    n._label_ranks  = CASE WHEN $rank IN coalesce(n._label_ranks, [])
                                           THEN coalesce(n._label_ranks, [$rank])
                                           ELSE coalesce(n._label_ranks, []) + [$rank] END,
                    n += $props
                SET n._min_rank       = CASE WHEN $rank < coalesce(n._min_rank, 2147483647)
                                             THEN $rank ELSE coalesce(n._min_rank, $rank) END,
                    n._class_conflict = (size(coalesce(n._label_ranks, [$rank])) > 1)
                RETURN n.uri AS uri
                """,
                uri=uri,
                name=name,
                type=entity_type,
                coarse_type=coarse_type,
                fine_qid=fine_qid,
                label=human_label,
                level_name=level_name,
                label_json=label_json,
                rank=rank,
                owner=user_id,
                job_id=job_id,
                origin=origin,
                props=_safe_props(ent.get("props")),
            )
            summary = result.consume()
            created += summary.counters.nodes_created

        return created

    @staticmethod
    def _write_relations(
        tx,
        job_id: str,
        relations: list[dict],
        label_json: str,
        rank: int,
        level_name: str,
        user_id: Optional[str] = None,
        corrected: Optional[set] = None,
        name_to_uri: Optional[dict] = None,
        source_document_id: Optional[str] = None,
        source_modified_at_ms: Optional[int] = None,
    ) -> int:
        """Create relationships between existing Entity nodes; return count created.

        Relations carry the same per-element classification labels as nodes, with
        the same union-on-match / most-permissive `_min_rank` semantics, plus the
        memory-layer provenance properties:
          - confidence        : per-triple trust score 0..1 (from relex/validation)
          - extraction_method : 'EXTRACTED' (INFERRED/AMBIGUOUS reserved for later)
          - _source_job       : KEX job uuid that produced the edge
          - _source_chunk     : originating chunk id, when the extractor supplies it
          - _source_doc       : source_documents uuid (P2b), when known
          - _source_doc_modified_at : that source document's modified time (epoch
                                ms, same unit as `asserted_at`), when known
        The MERGE stays idempotent (by head_uri, rel_type, tail_uri): re-extraction
        keeps the most-confident reading and never multiplies edges.

        `corrected` is the set of (head, rel_type, tail) the user has marked false;
        any matching triple is skipped so it can never be re-introduced.

        Head/tail are resolved to the node's stable `uri` via `name_to_uri`, and
        matched on uri. This is the fix for the duplicate-edge bug: matching on
        `{name}` cartesian-products over every same-named node, so one fact
        became N×M edges. Matching on the unique uri writes exactly one edge,
        and the MERGE makes re-ingesting the same fact idempotent.

        `source_document_id` / `source_modified_at_ms` are recorded on every
        edge written by THIS call (ON CREATE and ON MATCH, latest-wins
        alongside `asserted_at`) — like `asserted_at`, they reflect whichever
        job most recently asserted the edge, not the edge's original source.
        Both optional; absent leaves the edge exactly as it was before P2b.
        """
        corrected = corrected or set()
        name_to_uri = name_to_uri or {}
        created = 0
        skipped = 0
        for rel in relations:
            head_text = rel.get("head", "").strip()
            tail_text = rel.get("tail", "").strip()
            rel_type_raw = rel.get("type", "RELATED_TO")

            if not head_text or not tail_text:
                continue

            rel_type = _safe_rel_type(rel_type_raw)

            # Per-edge trust + provenance for the memory layer (A4 heat/trust,
            # A2 dossiers, A3 ground-truth ranking).
            #   confidence        : 0..1 from the extractor/validation (default
            #                       0.9 for a clean in-vocab type-checked triple).
            #   extraction_method : always "EXTRACTED" now; INFERRED / AMBIGUOUS
            #                       are reserved for later graph-inference passes.
            #   _source_chunk     : the chunk this relation came from, if the
            #                       extractor threaded one through (per-chunk
            #                       extraction); absent for whole-doc extraction.
            try:
                confidence = float(rel.get("confidence", 0.9))
            except (TypeError, ValueError):
                confidence = 0.9
            confidence = max(0.0, min(1.0, confidence))
            source_chunk = rel.get("source_chunk") or rel.get("chunk_id")

            # "Remember": never re-create a relationship the user corrected away.
            if (head_text, rel_type, tail_text) in corrected:
                skipped += 1
                logger.info(
                    f"KGBuilder: skipping corrected triple "
                    f"({head_text})-[{rel_type}]->({tail_text})"
                )
                continue

            head_uri = name_to_uri.get(head_text.lower())
            tail_uri = name_to_uri.get(tail_text.lower())

            # We need to use dynamic relationship types - build the query string
            # Neo4j does not allow parameterised relationship types, so we
            # embed the (already-sanitised) type string directly.
            #
            # Prefer matching on the unique uri (no fan-out). Fall back to a
            # deterministic single-node name match (ORDER BY uri, LIMIT 1) only
            # if the entity wasn't in this job's map (defensive).
            if head_uri and tail_uri:
                match_clause = (
                    "MATCH (h:Entity {uri: $head_uri})\n"
                    "                MATCH (t:Entity {uri: $tail_uri})"
                )
            else:
                match_clause = (
                    "MATCH (h:Entity {name: $head}) WITH h ORDER BY h.uri LIMIT 1\n"
                    "                MATCH (t:Entity {name: $tail}) WITH h, t ORDER BY t.uri LIMIT 1"
                )

            cypher = f"""
                {match_clause}
                MERGE (h)-[r:{rel_type}]->(t)
                ON CREATE SET
                    r._source_job      = $job_id,
                    r._source_jobs     = [$job_id],
                    r._source_chunk    = $source_chunk,
                    r.confidence       = $confidence,
                    r.extraction_method = 'EXTRACTED',
                    r._classification  = $level_name,
                    r._class_labels    = [$label_json],
                    r._label_ranks     = [$rank],
                    r._min_rank        = $rank,
                    r._class_conflict  = false,
                    r.created_at       = timestamp(),
                    r.asserted_at      = timestamp(),
                    r._source_doc      = $source_doc,
                    r._source_doc_modified_at = $source_doc_modified_at,
                    r._owner           = $owner,
                    r += $props
                ON MATCH SET
                    // Membership list before the latest-contributor pointer — see the
                    // node MERGE above for why the order matters.
                    r._source_jobs = CASE
                        WHEN $job_id IN coalesce(r._source_jobs,
                                 CASE WHEN r._source_job IS NULL THEN [] ELSE [r._source_job] END)
                        THEN coalesce(r._source_jobs, [r._source_job])
                        ELSE coalesce(r._source_jobs,
                                 CASE WHEN r._source_job IS NULL THEN [] ELSE [r._source_job] END)
                             + [$job_id] END,
                    r._source_job   = $job_id,
                    r._source_chunk = coalesce($source_chunk, r._source_chunk),
                    // Recency/lineage: bump on every re-extraction so retrieval can
                    // tell which competing fact about an entity was asserted most
                    // recently (latest-value-wins) — cheap, no LLM, no schema change.
                    r.asserted_at   = timestamp(),
                    // P2b: latest-wins alongside asserted_at — reflects whichever
                    // job most recently asserted the edge. Coalesce so a re-run
                    // without document identity (older caller) never blanks it.
                    r._source_doc      = coalesce($source_doc, r._source_doc),
                    r._source_doc_modified_at = coalesce($source_doc_modified_at, r._source_doc_modified_at),
                    // Idempotent re-extraction: keep the most-confident reading,
                    // never multiply edges (MERGE already dedups by h,rel,t).
                    r.confidence    = CASE WHEN $confidence > coalesce(r.confidence, 0.0)
                                           THEN $confidence ELSE coalesce(r.confidence, $confidence) END,
                    r.extraction_method = coalesce(r.extraction_method, 'EXTRACTED'),
                    r._class_labels = CASE WHEN $rank IN coalesce(r._label_ranks, [])
                                           THEN coalesce(r._class_labels, [$label_json])
                                           ELSE coalesce(r._class_labels, []) + [$label_json] END,
                    r._label_ranks  = CASE WHEN $rank IN coalesce(r._label_ranks, [])
                                           THEN coalesce(r._label_ranks, [$rank])
                                           ELSE coalesce(r._label_ranks, []) + [$rank] END,
                    r += $props
                SET r._min_rank       = CASE WHEN $rank < coalesce(r._min_rank, 2147483647)
                                             THEN $rank ELSE coalesce(r._min_rank, $rank) END,
                    r._class_conflict = (size(coalesce(r._label_ranks, [$rank])) > 1)
                RETURN r
            """
            result = tx.run(
                cypher,
                head=head_text,
                tail=tail_text,
                head_uri=head_uri,
                tail_uri=tail_uri,
                job_id=job_id,
                source_chunk=source_chunk,
                confidence=confidence,
                level_name=level_name,
                label_json=label_json,
                rank=rank,
                source_doc=source_document_id,
                source_doc_modified_at=source_modified_at_ms,
                owner=user_id,
                props=_safe_props(rel.get("props")),
            )
            summary = result.consume()
            created += summary.counters.relationships_created

        if skipped:
            logger.info(f"KGBuilder: skipped {skipped} corrected relationship(s)")
        return created

    @staticmethod
    def _count_nodes(tx) -> int:
        result = tx.run("MATCH (n:Entity) RETURN count(n) AS total")
        record = result.single()
        return record["total"] if record else 0


# Module-level singleton
_kg_builder = KGBuilder()


def get_kg_builder() -> KGBuilder:
    return _kg_builder
