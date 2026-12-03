-- 101: Extractions whose graph is gone are not offered for reuse.
--
-- Deleting a knowledge base removes the graph of every extraction no other
-- knowledge base references, but the job row stays `completed`. Sending the same
-- document again reused that row ("extracted before") and the target knowledge
-- base stayed empty. From this release on the purge flags such a row
-- (services/source_docs.rs: mark_graph_purged); this migration flags the rows
-- that lost their graph before.
--
-- A completed extraction of a document that no knowledge base references any
-- more is the best available sign of that. It also catches extractions that
-- were never linked to a knowledge base: those are extracted once more on the
-- next ingest, which is the safe side.
UPDATE jobs j
   SET result = COALESCE(j.result, '{}'::jsonb) || '{"graphPurged": true}'::jsonb
 WHERE j.status::text = 'completed'
   AND j.source_document_id IS NOT NULL
   AND NOT EXISTS (SELECT 1 FROM compilations c WHERE j.id = ANY(c.source_job_ids));
