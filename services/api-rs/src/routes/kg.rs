use axum::{extract::{Extension, Path, Query, State}, routing::{get, post, put}, Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use uuid::Uuid;
use neo4rs::{query as neo_query, Node, Relation};
use crate::{error::{AppError, Result}, middleware::auth::JwtClaims};

/// Validate a Neo4j node label to prevent Cypher injection.
/// A valid label must start with an ASCII letter and contain only
/// ASCII letters, digits, or underscores.
fn is_valid_neo4j_label(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        None    => false,
        Some(c) => c.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
    }
}

/// Fetch the effective clearance_rank for this request.
/// Takes the user's DB rank and caps it at api_key_rank when an API key was used.
pub(crate) async fn get_user_clearance_rank(db: &sqlx::PgPool, claims: &JwtClaims) -> i32 {
    clearance_rank_with_cap(db, claims).await.0
}

/// Effective clearance for this request PLUS whether it is CAPPED below the
/// owner's own clearance (a rank-limited API key, or a downgraded agent
/// session). Capped requests are "limited" by intent: list endpoints must NOT
/// show them UNCLASSIFIED compilations (`classification_level_id IS NULL`) —
/// those are owner-default content, visible only at full owner clearance or
/// via an explicit per-graph grant on the token. (Previously the NULL branch
/// bypassed every rank cap, so a PUBLIC-capped token could enumerate all of
/// the owner's unclassified graphs.)
pub(crate) async fn clearance_rank_with_cap(db: &sqlx::PgPool, claims: &JwtClaims) -> (i32, bool) {
    let db_rank = sqlx::query_scalar::<_, i32>("SELECT COALESCE(clearance_rank, 100) FROM users WHERE id = $1")
        .bind(claims.sub)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(100);
    // Per-session agent override wins (the chat handler already validated it: admin
    // → full access; non-admin → capped to their stored rank). It's `#[serde(skip)]`
    // so it can only be set in-process, never via a token.
    let effective = if let Some(o) = claims.agent_override_rank {
        // Still cap by any API-key rank: an admin deliberately driving a LOW-rank key
        // must not get full access through the override. (A JWT session has no
        // api_key_rank, so the board agent's i32::MAX override is unaffected.)
        match claims.api_key_rank { Some(k) => o.min(k), None => o }
    } else {
        match claims.api_key_rank { Some(key_rank) => db_rank.min(key_rank), None => db_rank }
    };
    // Stellvertreter-Freigabe (`clearanceRank` eines System-/Kontoschluessels): nur senken.
    let effective = crate::middleware::auth::apply_on_behalf(effective, claims.on_behalf_rank);
    (effective, effective < db_rank)
}

/// The EXPLICITLY granted knowledge bases of the current request — the token's
/// `api_key_grants` rows and nothing else.
///
/// Returns `Some(set)` when the request used a **KB-scoped** access token
/// (`api_keys.kb_scoped = true`); `None` for JWT auth and for unscoped tokens
/// (full owner access; grants merely raise clearance). The set may be empty (a
/// scoped token with no grants can write nowhere).
///
/// This is the WRITE authority. Reads additionally honour the token's
/// classification scope (`api_key_scope`, migration 089) — a class never grants
/// writing, because "may read everything internal" must not become "may write
/// into everything internal".
///
/// Migration 078 - "Codebase access": a token with `code_access = false` never
/// gets CODE compilations back here, so a granted code knowledge base is simply
/// not part of its scope (invisible, not merely unreadable).
pub(crate) async fn api_key_grant_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> Option<std::collections::HashSet<Uuid>> {
    let key_id = claims.api_key_id?;
    let row: Option<(bool, bool)> = sqlx::query_as(
        "SELECT kb_scoped, code_access FROM api_keys WHERE id = $1"
    ).bind(key_id).fetch_optional(db).await.ok().flatten();
    let Some((scoped, code_access)) = row else { return None; };
    if !scoped { return None; }
    let sql = if code_access {
        "SELECT compilation_id FROM api_key_grants WHERE api_key_id = $1"
    } else {
        "SELECT g.compilation_id FROM api_key_grants g
         JOIN compilations c ON c.id = g.compilation_id
         WHERE g.api_key_id = $1 AND c.type::text <> 'CODE'"
    };
    let rows: Vec<(Uuid,)> = sqlx::query_as(sql)
        .bind(key_id).fetch_all(db).await.unwrap_or_default();
    Some(rows.into_iter().map(|(c,)| c).collect())
}

/// Wurzelordner der persoenlichen Ablage. Was darunter liegt, faellt NIE in einen
/// Klassen-Scope: `Users/<localpart>/…` ist die persoenliche Wissensbasis eines
/// Kollegen (Ablageregel, die Anvil beim Provisionieren setzt) und als solche
/// nichts, was eine Freigabeklasse oeffnen darf — auch wenn sie, wie heute jede
/// frisch angelegte, nur INTERNAL eingestuft ist.
pub(crate) const PERSONAL_ROOT_FOLDER: &str = "Users";

/// Einstufungs-Rang einer Wissensbasis: der explizite Level (auch ein eigener),
/// sonst die Alt-Spalte `compilations.classification`.
///
/// Die Alt-Spalte ist der Normalfall — `classification_level_id` steht bei den
/// allermeisten Graphen auf NULL, `classification` dagegen immer (Vorgabe
/// INTERNAL). Ein unbekanntes Label zaehlt als HOECHSTE Stufe: eine Einstufung,
/// die wir nicht kennen, darf keine Klasse oeffnen.
pub(crate) fn classification_rank_of(level_rank: Option<i32>, legacy: &str) -> i32 {
    if let Some(r) = level_rank { return r; }
    match legacy {
        "PUBLIC" => 0,
        "INTERNAL" => 100,
        "CONFIDENTIAL" => 200,
        _ => 300,
    }
}

/// Faellt diese Wissensbasis in die Freigabeklasse `class_rank`?
///
/// Zwei Bedingungen, beide fail-closed: sie liegt NICHT in der persoenlichen
/// Ablage (`root_folder`, der WURZELordner ihres Ordnerpfads — ein Graph ohne
/// Ordner kommt hier gar nicht erst an), und ihre Einstufung liegt hoechstens
/// auf der Klasse. "Hoechstens" statt "genau", weil GCTRLs Freigabeleiter
/// ueberall so laeuft (rank <= clearance): wer Intern sehen darf, sieht auch
/// Oeffentlich.
pub(crate) fn class_scope_admits(comp_rank: i32, root_folder: &str, class_rank: i32) -> bool {
    root_folder != PERSONAL_ROOT_FOLDER && comp_rank <= class_rank
}

/// Die Wissensbasen, die dem Token ueber seine FREIGABEKLASSE offenstehen
/// (Migration 089, `api_keys.class_scope_level_id`) — ohne Klasse `None`, und
/// das kostet genau eine Abfrage, die jedes bestehende Token ohnehin macht.
///
/// Die Klasse ist eine Regel statt einer Aufzaehlung: sie trifft auch Graphen,
/// die es beim Ausstellen des Tokens noch nicht gab. Sie ist nach oben durch die
/// Freigabestufe des Tokens gedeckelt (`max_clearance_rank`) — ein Token mit
/// Klasse "vertraulich", aber interner Freigabe, sieht nur Internes.
pub(crate) async fn api_key_class_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> Option<Vec<Uuid>> {
    let key_id = claims.api_key_id?;
    let row: Option<(Option<Uuid>, i32)> = sqlx::query_as(
        "SELECT class_scope_level_id, max_clearance_rank FROM api_keys WHERE id = $1"
    ).bind(key_id).fetch_optional(db).await.ok().flatten();
    let (Some(level_id), key_rank) = row? else { return None; };
    let level_rank: Option<i32> = sqlx::query_scalar(
        "SELECT rank FROM classification_levels WHERE id = $1"
    ).bind(level_id).fetch_optional(db).await.ok().flatten();
    // Eine geloeschte Klasse oeffnet nichts (statt versehentlich alles).
    let class_rank = level_rank?.min(key_rank);

    // Ordnerwurzel je Graph: die Ablage entscheidet mit, nicht nur die Einstufung.
    // Graphen OHNE Ordner sind nicht dabei (INNER JOIN) — ein unabgelegter Graph
    // ist niemandem zugeordnet und soll nicht automatisch der Klasse zufallen.
    let rows: Vec<(Uuid, Option<i32>, String, String)> = sqlx::query_as(
        "WITH RECURSIVE roots AS (
             SELECT id, name AS root_name FROM kg_folders
              WHERE user_id = $1 AND parent_folder_id IS NULL
             UNION ALL
             SELECT f.id, r.root_name FROM kg_folders f
               JOIN roots r ON f.parent_folder_id = r.id
              WHERE f.user_id = $1
         )
         SELECT c.id, cl.rank, c.classification::text, r.root_name
           FROM compilations c
           JOIN roots r ON r.id = c.folder_id
           LEFT JOIN classification_levels cl ON cl.id = c.classification_level_id
          WHERE c.user_id = $1
            AND ($2 OR c.type::text <> 'CODE')"
    ).bind(claims.sub).bind(claims.code_access).fetch_all(db).await.unwrap_or_default();

    Some(
        rows.into_iter()
            .filter(|(_, lvl, legacy, root)| {
                class_scope_admits(classification_rank_of(*lvl, legacy), root, class_rank)
            })
            .map(|(id, _, _, _)| id)
            .collect(),
    )
}

/// READ-scope of the current request: die explizit gegranteten Wissensbasen
/// PLUS die der Freigabeklasse (Migration 089).
///
/// Dieselbe Vertragslage wie bisher — `None` heisst "keine Beschraenkung" (JWT
/// oder Voll-Token), `Some(leer)` heisst "sieht nichts". Jede Lesestelle, die
/// frueher `api_key_scope` rief, ruft weiterhin diese Funktion und bekommt die
/// Klasse automatisch mit; die SCHREIB-Stellen rufen `api_key_grant_scope`.
pub(crate) async fn api_key_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> Option<std::collections::HashSet<Uuid>> {
    let mut set = api_key_grant_scope(db, claims).await?;
    if let Some(class_ids) = api_key_class_scope(db, claims).await {
        set.extend(class_ids);
    }
    Some(set)
}

/// Die Freigabeklasse entscheidet ueber FREMDES Wissen — deshalb liegt ihre Regel in
/// reinen Funktionen und wird hier festgenagelt. Zwei Dinge duerfen nie verrutschen:
/// eine Klasse oeffnet nichts oberhalb ihrer Stufe, und sie oeffnet nie eine
/// persoenliche Wissensbasis.
#[cfg(test)]
mod class_scope_tests {
    use super::*;

    const PUBLIC: i32 = 0;
    const INTERNAL: i32 = 100;
    const CONFIDENTIAL: i32 = 200;

    #[test]
    fn klasse_intern_sieht_intern_und_oeffentlich() {
        assert!(class_scope_admits(INTERNAL, "Projects", INTERNAL));
        assert!(class_scope_admits(PUBLIC, "Global", INTERNAL));
    }

    #[test]
    fn klasse_intern_sieht_nie_vertraulich() {
        assert!(!class_scope_admits(CONFIDENTIAL, "Projects", INTERNAL));
        assert!(!class_scope_admits(300, "Global", INTERNAL));
    }

    #[test]
    fn persoenliche_wissensbasen_bleiben_aussen_vor() {
        // Auch OEFFENTLICH eingestuft und auch fuer die hoechste Klasse: was unter
        // Users/ liegt, gehoert einem Kollegen persoenlich.
        for class in [PUBLIC, INTERNAL, CONFIDENTIAL, 300] {
            assert!(!class_scope_admits(PUBLIC, PERSONAL_ROOT_FOLDER, class),
                "Users/ darf in keiner Klasse auftauchen (class={class})");
        }
    }

    #[test]
    fn unbekannte_einstufung_zaehlt_als_hoechste() {
        assert_eq!(classification_rank_of(None, "RESTRICTED"), 300);
        assert_eq!(classification_rank_of(None, "STRICTLY_CONFIDENTIAL"), 300);
        assert_eq!(classification_rank_of(None, "irgendwas"), 300);
        assert!(!class_scope_admits(classification_rank_of(None, "irgendwas"), "Projects", INTERNAL));
    }

    #[test]
    fn alt_spalte_traegt_die_regel_wenn_kein_level_gesetzt_ist() {
        // classification_level_id ist bei fast allen Graphen NULL — ohne die
        // Alt-Spalte waere die Klasse entweder leer oder viel zu weit.
        assert_eq!(classification_rank_of(None, "PUBLIC"), 0);
        assert_eq!(classification_rank_of(None, "INTERNAL"), 100);
        assert_eq!(classification_rank_of(None, "CONFIDENTIAL"), 200);
    }

    #[test]
    fn eigener_level_schlaegt_die_alt_spalte() {
        // Ein eigenes Level mit Rang 250 auf einer Zeile, die in der Alt-Spalte
        // noch INTERNAL sagt: es zaehlt das Level.
        assert_eq!(classification_rank_of(Some(250), "INTERNAL"), 250);
        assert!(!class_scope_admits(classification_rank_of(Some(250), "INTERNAL"), "Projects", INTERNAL));
    }

    /// Waechter auf Quelltextebene: die SCHREIB-Tore duerfen nie auf den
    /// Lese-Scope umgestellt werden. Sonst duerfte ein Token mit Klasse "intern"
    /// in jede interne Wissensbasis des Kontos schreiben — auch in die, die es
    /// nur sehen sollte.
    #[test]
    fn class_scope_never_widens_writes() {
        let src = include_str!("kg.rs");
        // Die Nadel wird zusammengesetzt, damit sie nicht als Ganzes im Quelltext
        // steht - sonst faende `find` diesen Test statt der Funktion.
        for name in ["enforce_kb_write_scope", "api_key_write_scope"] {
            let needle = format!("pub(crate) async fn {name}(");
            let start = src.find(&needle).unwrap_or_else(|| panic!("{name} nicht gefunden"));
            let body = &src[start..];
            let end = body.find("
}
").expect("Funktionsende nicht gefunden");
            let body = &body[..end];
            assert!(body.contains("api_key_grant_scope(db, claims)"),
                "{name} muss den Grant-Scope benutzen");
            assert!(!body.contains("api_key_scope(db, claims)"),
                "{name} benutzt den Lese-Scope - die Freigabeklasse wuerde damit Schreibrechte geben");
        }
    }
}

/// The set of source-job ids a token may traverse in the graph. `None` = no
/// restriction (JWT session, or a full-owner token with every capability on).
/// `Some(empty)` = the token may see nothing → the caller returns no results.
/// Graph nodes/edges carry `_source_jobs` (every contributing job), so
/// `neo4j::job_scope` confines the request to those knowledge bases — this
/// closes the hole where the global graph tools (search_entities / get_entity /
/// get_neighbors / shortest_path / graph_search) enforced only owner + rank and let a
/// KB-scoped token enumerate the owner's ENTIRE graph across KB boundaries.
///
/// Two ways to end up scoped:
///   * **KB-scoped token** — the union of `source_job_ids` across its granted
///     compilations (CODE ones already dropped by `api_key_scope` when the
///     Codebase-access capability is off).
///   * **Unscoped (full-owner) token with `code_access = false`** (migration 078)
///     — narrowed to the jobs of the owner's NON-CODE compilations, so code nodes
///     disappear from every graph read instead of only from the code tools.
///
/// Narrowing caveat for that second case: job scope is a positive allow-list, so
/// an ORPHAN node (one whose `_source_jobs` are not referenced by any compilation
/// of the owner) becomes invisible to such a token too. That is the conservative
/// direction — the capability only ever removes access — but it does mean a
/// no-code full-owner token sees slightly less than "everything except code".
pub(crate) async fn api_key_scoped_jobs(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> Option<Vec<String>> {
    let comp_ids: Vec<Uuid> = match api_key_scope(db, claims).await {
        Some(set) => {
            if set.is_empty() { return Some(Vec::new()); }
            set.into_iter().collect()
        }
        None => {
            // JWT session, or a full-owner token that still has Codebase access:
            // no job restriction at all (unchanged behaviour).
            if claims.api_key_id.is_none() || claims.code_access { return None; }
            // Migration 078 — unscoped token, Codebase access off: switch the
            // graph reads onto job scope over the owner's non-CODE knowledge bases.
            let jobs: Vec<Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT unnest(source_job_ids) FROM compilations
                 WHERE user_id = $1 AND type::text <> 'CODE'"
            ).bind(claims.sub).fetch_all(db).await.unwrap_or_default();
            return Some(jobs.into_iter().map(|j| j.to_string()).collect());
        }
    };
    let jobs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT unnest(source_job_ids) FROM compilations WHERE id = ANY($1)"
    ).bind(&comp_ids).fetch_all(db).await.unwrap_or_default();
    Some(jobs.into_iter().map(|j| j.to_string()).collect())
}

/// The job ids whose text CHUNKS this request may read — the chunk-side twin of
/// `api_key_scoped_jobs`. Same contract: `None` = no restriction, `Some(empty)` =
/// nothing visible (the caller returns no chunks and does not even ask KEX).
///
/// Chunks are keyed by JOB, not by compilation: `text_chunks.compilation_id` is
/// NULL on a large share of chunks (which is why KEX treats `compilation_id` as a
/// soft preference with an owner-corpus fallback), while `job_id` is always
/// written. Until 2026-09-17 chunk retrieval was scoped by owner + clearance only,
/// so a KB-scoped token read passages out of every other knowledge base of the
/// account — through `search_chunks`, and through the answer + citations of
/// `/rag/query`. See docs/security/2026-09-17-chunk-scope.md.
///
///   * `compilation_id` given → the `source_job_ids` of THAT compilation, and only
///     when the caller owns it and (KB-scoped token) holds a grant on it / (Codebase
///     access off) it is not a CODE graph. Anything else → `Some(empty)`: an empty
///     result, never an error that would confirm the compilation exists. This makes
///     `compilationId` a HARD filter for every caller, JWT sessions included.
///     A WIKI compilation has no jobs of its own — it distils from RAW sources — so
///     it resolves to the jobs of its sources (for a KB-scoped token: only the
///     sources that token is granted as well).
///   * no `compilation_id` → `api_key_scoped_jobs`, i.e. unchanged (`None`) for a
///     JWT session or an unrestricted full-owner token.
///
/// EVERY chunk read must go through this (guard test:
/// `every_kex_search_call_site_is_job_scoped`).
pub(crate) async fn chunk_job_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    compilation_id: Option<Uuid>,
) -> Option<Vec<String>> {
    let Some(cid) = compilation_id else { return api_key_scoped_jobs(db, claims).await; };
    let scope = api_key_scope(db, claims).await;
    if matches!(&scope, Some(set) if !set.contains(&cid)) { return Some(Vec::new()); }
    if !claims.code_access && compilation_is_code(db, cid).await { return Some(Vec::new()); }
    // The compilation itself plus, for a WIKI, the RAW graphs it distils from
    // (`wiki_sources`, and the legacy single-source mirror column).
    let mut comp_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT source_compilation_id FROM wiki_sources WHERE wiki_compilation_id = $1
         UNION
         SELECT wiki_source_compilation_id FROM compilations
          WHERE id = $1 AND wiki_source_compilation_id IS NOT NULL"
    ).bind(cid).fetch_all(db).await.unwrap_or_default();
    if let Some(ref set) = scope { comp_ids.retain(|c| set.contains(c)); }
    comp_ids.push(cid);
    // `user_id = $2` is the ownership check: a foreign (or unknown) compilation id
    // contributes no jobs and the result is the same empty list.
    let jobs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT unnest(COALESCE(source_job_ids, '{}'::uuid[])) FROM compilations
         WHERE id = ANY($1) AND user_id = $2"
    ).bind(&comp_ids).bind(claims.sub).fetch_all(db).await.unwrap_or_default();
    Some(jobs.into_iter().map(|j| j.to_string()).collect())
}

/// KEX `/search` rejects a query over 2000 characters with a 400, which reached a
/// chat client as "no chunks" — a pasted text got no knowledge-base context at all
/// (Anvil Prod, 2026-10-13/16: 2930 and 7581 characters). Searching with the first
/// 2000 characters answers instead. Counted in chars, as Python's `len` counts them.
pub(crate) const KEX_MAX_QUERY_CHARS: usize = 2000;

pub(crate) fn kex_search_query(query: &str) -> String {
    query.trim().chars().take(KEX_MAX_QUERY_CHARS).collect()
}

/// Caller-supplied chunk `limit`: default 5, clamped to 1..=50.
pub(crate) fn clamp_chunk_limit(requested: Option<i64>) -> usize {
    requested.unwrap_or(5).clamp(1, 50) as usize
}

/// How many chunks to ask KEX for. Unscoped: exactly what was requested. Under a
/// job scope: over-fetch (x10, capped at 60) so that `retain_allowed_chunks` still
/// has enough left after dropping foreign hits when the KEX image predates the
/// `job_ids` filter and ranks the whole owner corpus.
pub(crate) fn chunk_fetch_limit(limit: usize, scoped: bool) -> usize {
    if scoped { (limit.saturating_mul(10)).min(60).max(limit) } else { limit }
}

/// Defense in depth, independent of the KEX image version: keep only the chunks
/// whose job is in the allow-list, THEN cut to `limit`. No scope (`None`) returns
/// the input untouched. Under a scope a chunk WITHOUT a job id is dropped — it
/// cannot be attributed to a knowledge base, so it fails closed. Generic over the
/// chunk type because agent.rs handles raw JSON and rag.rs a typed struct.
pub(crate) fn retain_allowed_chunks<T>(
    chunks: Vec<T>,
    allowed: Option<&std::collections::HashSet<String>>,
    limit: usize,
    job_of: impl Fn(&T) -> Option<&str>,
) -> Vec<T> {
    let Some(allowed) = allowed else { return chunks; };
    chunks
        .into_iter()
        .filter(|c| job_of(c).is_some_and(|j| allowed.contains(&j.to_ascii_lowercase())))
        .take(limit)
        .collect()
}

/// The compilations this request's API key holds a READ-ONLY grant on (migration
/// 088, `api_key_grants.read_only`). Empty for JWT sessions and for keys without
/// such grants. Independent of `kb_scoped`: a read-only grant is honoured on an
/// unscoped key too, so a caller can never widen a grant by using a full key.
pub(crate) async fn api_key_read_only_grants(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> std::collections::HashSet<Uuid> {
    let Some(key_id) = claims.api_key_id else { return Default::default(); };
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT compilation_id FROM api_key_grants WHERE api_key_id = $1 AND read_only"
    ).bind(key_id).fetch_all(db).await.unwrap_or_default();
    rows.into_iter().map(|(c,)| c).collect()
}

/// The knowledge bases this request may WRITE into: the EXPLICIT grants
/// (`api_key_grant_scope`) minus the read-only ones. Same `None` = unrestricted /
/// `Some(empty)` = nothing contract. Used where a write has to pick a DEFAULT
/// target (job linking, create_extraction): a read-only grant must never become
/// the silent default of a store.
///
/// Bewusst NICHT `api_key_scope`: die Freigabeklasse (Migration 089) oeffnet nur
/// das Lesen. Sonst waere die Vorgabe-Zielbasis eines Tokens plotzlich
/// irgendeine fremde Wissensbasis derselben Klasse.
pub(crate) async fn api_key_write_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
) -> Option<std::collections::HashSet<Uuid>> {
    let mut set = api_key_grant_scope(db, claims).await?;
    let ro = api_key_read_only_grants(db, claims).await;
    if !ro.is_empty() { set.retain(|c| !ro.contains(c)); }
    Some(set)
}

pub(crate) const READ_ONLY_GRANT_DENIED: &str =
    "This access token has read-only access to that knowledge base";

/// Write-scope guard: a KB-scoped token may only WRITE into a compilation in its
/// EXPLICIT grant set, and (migration 088) no token may write into a compilation
/// it holds a READ-ONLY grant on. JWT callers pass through (ownership is enforced
/// at the SQL/tool layer as before). Returns Forbidden otherwise.
///
/// `api_key_grant_scope`, nicht `api_key_scope`: eine Freigabeklasse (Migration
/// 089) erlaubt LESEN in ihrer Stufe, nie Schreiben. Wer in eine fremde
/// Wissensbasis schreiben koennen soll, braucht weiterhin einen Grant darauf.
/// Waechtertest: `class_scope_never_widens_writes`.
pub(crate) async fn enforce_kb_write_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    compilation_id: Uuid,
) -> Result<()> {
    if let Some(set) = api_key_grant_scope(db, claims).await {
        if !set.contains(&compilation_id) {
            return Err(AppError::Forbidden(
                "This access token is not scoped to that knowledge base".into(),
            ));
        }
    }
    if api_key_read_only_grants(db, claims).await.contains(&compilation_id) {
        return Err(AppError::Forbidden(READ_ONLY_GRANT_DENIED.into()));
    }
    Ok(())
}

/// Is this compilation a CODE knowledge base? One cheap lookup, shared by the
/// read gate (`effective_rank_for_compilation`) and the write gate
/// (`enforce_code_capability`) so the two can never disagree on what "code" is.
pub(crate) async fn compilation_is_code(db: &sqlx::PgPool, compilation_id: Uuid) -> bool {
    let ctype: Option<String> = sqlx::query_scalar(
        "SELECT type::text FROM compilations WHERE id = $1"
    ).bind(compilation_id).fetch_optional(db).await.ok().flatten();
    ctype.as_deref() == Some("CODE")
}

/// Codebase-access capability guard for MUTATIONS of a specific compilation
/// (migration 078). Reads are denied through `effective_rank_for_compilation`
/// (i32::MIN); this is the other half: a token with the capability off must not
/// be able to delete, rename, reclassify, refresh, distil or reschedule a CODE
/// knowledge base either. Costs one query, and only when the capability is off.
pub(crate) async fn enforce_code_capability(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    compilation_id: Uuid,
) -> Result<()> {
    if claims.code_access { return Ok(()); }
    if compilation_is_code(db, compilation_id).await {
        return Err(AppError::Forbidden(
            "This access token has Codebase access disabled - code knowledge bases cannot be modified".into(),
        ));
    }
    Ok(())
}

/// Effective clearance rank for reading a specific compilation.
///
/// Starts from the request's base clearance (already capped by any API-key rank)
/// and RAISES it when the access token used carries an explicit per-graph grant
/// for this compilation: a grant with NULL `granted_rank` gives full access to
/// that graph (`i32::MAX`); otherwise it raises the cap to `granted_rank`. This
/// is how a PUBLIC-clearance agent token can be allowed into one specific
/// confidential graph without widening its access anywhere else.
///
/// A KB-scoped token that targets a compilation OUTSIDE its grant set is DENIED
/// outright (returns `i32::MIN`), so even PUBLIC content there stays invisible.
pub(crate) async fn effective_rank_for_compilation(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    compilation_id: Uuid,
) -> i32 {
    // "Codebase access" off (migration 078): a CODE knowledge base is denied
    // outright for this token, exactly like an out-of-scope compilation. Only
    // costs a query when the capability is actually switched off.
    if !claims.code_access && compilation_is_code(db, compilation_id).await {
        return i32::MIN;
    }
    // KB-scoped tokens: deny anything outside the assigned knowledge base(s).
    if let Some(set) = api_key_scope(db, claims).await {
        if !set.contains(&compilation_id) { return i32::MIN; }
    }
    let base = get_user_clearance_rank(db, claims).await;
    let Some(key_id) = claims.api_key_id else { return base; };
    let grant: Option<(Option<i32>,)> = sqlx::query_as(
        "SELECT granted_rank FROM api_key_grants WHERE api_key_id = $1 AND compilation_id = $2"
    ).bind(key_id).bind(compilation_id).fetch_optional(db).await.ok().flatten();
    let raised = match grant {
        Some((Some(r),)) => base.max(r),
        Some((None,))    => i32::MAX,
        None             => base,
    };
    // Ein Grant hebt die Freigabe des TOKENS — nie die des Nutzers, fuer den ein
    // System-/Kontoschluessel stellvertretend liest (`clearanceRank`).
    crate::middleware::auth::apply_on_behalf(raised, claims.on_behalf_rank)
}

#[derive(Deserialize)]
struct CreateComp {
    name: String,
    description: Option<String>,
    classification: Option<String>,
    #[serde(rename = "sourceJobIds")] source_job_ids: Option<Vec<Uuid>>,
    /// "RAW" (default) or "WIKI". RAW = graph compilation; WIKI = distilled
    /// human-readable view over a single RAW source compilation.
    #[serde(rename = "type")] comp_type: Option<String>,
    /// Required when `type == "WIKI"`: the RAW compilation this wiki distils from.
    #[serde(rename = "wikiSourceCompilationId")] wiki_source_compilation_id: Option<Uuid>,
    /// File the new KB straight away. `folderPath` (e.g. ["Users","fabio"]) is
    /// find-or-create and wins over `folderId`. Without one of these a caller has
    /// to create and then move, which is two round-trips and — far worse — a step
    /// every caller has so far been free to forget, leaving graphs in the root.
    /// Exception: a CODE compilation with neither is never left unfiled — it
    /// defaults to `Users/<name>/Code` (see `default_code_folder`), because a
    /// Codebase KB left at the tree root is exactly the clutter this field
    /// exists to prevent, and callers ingesting a repo already forget it most.
    #[serde(rename = "folderId")] folder_id: Option<Uuid>,
    #[serde(rename = "folderPath")] folder_path: Option<Vec<String>>,
    /// Privacy posture of the NEW graph ("open" | "cloaked" | "local_only").
    ///
    /// Deliberately asymmetric to the update handler, which rejects `privacyMode` from an
    /// access token: there, a delegated key could loosen a posture its owner had chosen, so
    /// only a signed-in session may flip it. At CREATION there is no prior posture and no
    /// other party's choice to override — the caller creating the graph is the one deciding
    /// how it should live, and the column default ("open") is the loosest value anyway, so
    /// nothing here can weaken anything. Without this, an integration creating graphs on a
    /// user's behalf (Anvil's project rooms) could never file them as `cloaked`.
    #[serde(rename = "privacyMode")] privacy_mode: Option<String>,
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    /// Filter to one folder (`"root"` = graphs without a folder). The folder view
    /// used to filter the 20 newest graphs client-side, so a folder holding older
    /// graphs opened empty under a non-zero card count.
    #[serde(rename = "folderId")] folder_id: Option<String>,
    /// Filter to one compilation type (RAW | WIKI | CODE). The wiki page used to
    /// pick WIKIs out of the N newest graphs client-side, so on an instance with
    /// more graphs than the limit an older wiki vanished ("No wikis yet").
    #[serde(rename = "type")] comp_type: Option<String>,
    /// Case-insensitive substring match on the name. Search is always GLOBAL:
    /// when `q` is non-blank, `folderId` is ignored so a hit in another folder
    /// is found; rows carry `folderId` so the UI can show where it lives.
    q: Option<String>,
}

/// Escape the LIKE metacharacters in user input so `%`/`_` match literally
/// (the query uses the default `\` escape character).
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

pub fn router() -> Router<Arc<crate::models::AppState>> {
    Router::new()
        .route("/compilations",                         get(list).post(create))
        .route("/compilations/:id",                     get(get_one).put(update).delete(delete_one))
        .route("/compilations/:id/refresh",             post(refresh))
        .route("/compilations/:id/distill",             post(distill))
        .route("/compilations/:id/communities",         post(communities))
        .route("/compilations/:id/wiki",                get(list_wiki_pages))
        .route("/compilations/:id/wiki/sources",        get(get_wiki_sources).put(set_wiki_sources))
        .route("/compilations/:id/wiki-graph",          get(wiki_graph))
        .route("/compilations/:id/wiki/:slug",          get(get_wiki_page))
        .route("/compilations/:id/schedule",            put(set_schedule))
        .route("/compilations/:id/audit",               get(get_audit))
        .route("/compilations/:id/acl",                 get(get_acl).put(set_acl))
        .route("/compilations/:id/graph",               get(get_graph))
        .route("/compilations/:id/export",              get(export_compilation))
        .route("/compilations/:id/entity/:name",        get(entity_detail))
        .route("/dossier",                              get(get_dossier))
        .route("/dossier/pin",                          post(pin_dossier))
        .route("/relationship",                         post(add_relationship).delete(delete_relationship))
        .route("/node",                                 axum::routing::delete(delete_node))
        .route("/corrections",                          get(list_corrections))
        .route("/conflicts/:id/resolve",                post(resolve_fact_conflict))
        .route("/merge-reviews/:id/resolve",            post(resolve_merge_review))
        .route("/merge-rules",                          get(list_merge_rules).post(create_merge_rule))
        .route("/merge-rules/:id/apply",                post(apply_merge_rule))
        .route("/merge-rules/:id/retire",               post(retire_merge_rule))
        .route("/graph/search",                         get(graph_search))
        .route("/graph/entity/:name/neighbors",         get(entity_neighbors))
        .route("/graph/entity/:name/lineage",           get(entity_lineage))
        .route("/compilations/:id/lineage",             get(get_compilation_lineage))
        .route("/folders",                              get(list_folders).post(create_folder))
        .route("/folders/:id",                          put(update_folder).delete(delete_folder))
        .route("/folders/move/:compilation_id",         put(move_compilation_to_folder))
        .route("/source-documents",                     get(list_source_documents))
}

// ── Source document identity + version chains (P2b) ──────────────────────────

#[derive(Deserialize)]
struct SourceDocQuery { path: String }

/// GET /api/kg/source-documents?path=... — list the version chain for one
/// (user, path) source document, newest version first. Returns a hash prefix
/// (not the full sha256) so the response stays light for display purposes.
async fn list_source_documents(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Query(q): Query<SourceDocQuery>,
) -> Result<Json<Value>> {
    let rows = sqlx::query_as::<_, (
        Uuid, i32, String, Option<String>, Option<chrono::DateTime<chrono::Utc>>,
        bool, chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>,
    )>(
        "SELECT id, version, content_hash, name, modified_at,
                latest, first_ingested_at, last_ingested_at
           FROM source_documents
          WHERE user_id = $1 AND path = $2
          ORDER BY version DESC"
    )
    .bind(claims.sub)
    .bind(&q.path)
    .fetch_all(&state.db)
    .await?;

    let versions: Vec<Value> = rows.into_iter().map(|(
        id, version, hash, name, modified_at, latest, first_ingested_at, last_ingested_at,
    )| {
        json!({
            "id":              id,
            "version":         version,
            "hashPrefix":      &hash[..hash.len().min(12)],
            "name":            name,
            "modifiedAt":      modified_at,
            "latest":          latest,
            "firstIngestedAt": first_ingested_at,
            "lastIngestedAt":  last_ingested_at,
        })
    }).collect();

    Ok(Json(json!({ "path": q.path, "versions": versions })))
}

// ── Folders (workspace organisation) ──────────────────────────────────────────

#[derive(Deserialize)]
struct CreateFolder {
    name: String,
    #[serde(rename = "parentFolderId")] parent_folder_id: Option<Uuid>,
}

#[derive(Deserialize)]
struct UpdateFolder {
    name: Option<String>,
    #[serde(rename = "parentFolderId")] parent_folder_id: Option<Option<Uuid>>,
}

#[derive(Deserialize)]
struct MoveToFolder {
    #[serde(rename = "folderId")] folder_id: Option<Uuid>,
}

/// Reshaping the folder tree is an OWNER action. All Anvil colleagues share one GCTRL
/// account, so a kb-scoped key — handed out per project and per person — could otherwise
/// rename, re-parent or delete every folder in the account, and move any of the owner's
/// compilations, including ones it holds no grant on. None of that is needed by a scoped
/// integration: Anvil provisions and files with the system token.
async fn deny_scoped_folder_write(db: &sqlx::PgPool, claims: &JwtClaims) -> Result<()> {
    if api_key_scope(db, claims).await.is_some() {
        return Err(AppError::Forbidden(
            "This access token is scoped to specific knowledge bases and cannot change folders".into(),
        ));
    }
    Ok(())
}

/// Folders are per-user, so EVERY folder id that arrives from a client must pass
/// through here first. A bare `WHERE id=$1 AND user_id=$2` UPDATE affects 0 rows
/// for a foreign id and still answers 200 — and a compilation left pointing at a
/// foreign folder renders in neither the root nor any folder: it disappears from
/// the UI entirely. The TypeScript API this service replaced did check.
async fn folder_owned(db: &sqlx::PgPool, user_id: Uuid, folder_id: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, i32>("SELECT 1 FROM kg_folders WHERE id = $1 AND user_id = $2")
        .bind(folder_id).bind(user_id)
        .fetch_optional(db).await?
        .ok_or(AppError::NotFound)?;
    Ok(())
}

/// Does `candidate` sit inside the subtree rooted at `folder`? Walks parents
/// upward from `candidate`. Depth-capped rather than recursive-CTE because
/// production data predates the cycle check below and may already contain one —
/// hitting the cap is treated as "yes", so a cyclic tree refuses further moves
/// instead of hanging.
async fn is_descendant(db: &sqlx::PgPool, user_id: Uuid, candidate: Uuid, folder: Uuid) -> Result<bool> {
    let mut cur = Some(candidate);
    for _ in 0..32 {
        let Some(id) = cur else { return Ok(false) };
        if id == folder { return Ok(true); }
        cur = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT parent_folder_id FROM kg_folders WHERE id = $1 AND user_id = $2"
        ).bind(id).bind(user_id).fetch_optional(db).await?.flatten();
    }
    Ok(true)
}

/// Find-or-create every segment of a folder path and return the leaf id — the
/// one place server-side code (registration seed, connectors) creates folders.
/// `ORDER BY created_at` makes a pre-existing duplicate resolve to the same
/// folder every time instead of growing a third one.
pub(crate) async fn ensure_folder_path(db: &sqlx::PgPool, user_id: Uuid, segments: &[&str]) -> Result<Uuid> {
    let mut parent: Option<Uuid> = None;
    for raw in segments {
        let name = raw.trim();
        if name.is_empty() { continue; }
        let existing = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM kg_folders \
             WHERE user_id = $1 AND name = $2 AND parent_folder_id IS NOT DISTINCT FROM $3 \
             ORDER BY created_at ASC LIMIT 1"
        ).bind(user_id).bind(name).bind(parent).fetch_optional(db).await?;
        parent = Some(match existing {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO kg_folders (id, user_id, name, parent_folder_id) VALUES ($1, $2, $3, $4)")
                    .bind(id).bind(user_id).bind(name).bind(parent)
                    .execute(db).await?;
                id
            }
        });
    }
    parent.ok_or_else(|| AppError::BadRequest("Folder path must not be empty".into()))
}

/// Pure: the `Users/<local-part-of-email>` path segments a user's default
/// folder lives under. Splits at '@', trims, and falls back to the raw user id
/// when the email is absent or empty after trimming. `auth::seed_user_folder`
/// delegates here so the two call sites can never drift apart.
pub(crate) fn user_folder_segments(email: Option<&str>, user_id: Uuid) -> Vec<String> {
    let local = email
        .and_then(|e| e.split('@').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| user_id.to_string());
    vec!["Users".to_string(), local]
}

/// The default home for a CODE compilation when the caller passed neither
/// `folderPath` nor `folderId`: `Users/<name>/Code`, find-or-create. Reads the
/// owner's email once so this stays in lock-step with `user_folder_segments`
/// (and therefore with wherever `Users/<name>` was already seeded).
pub(crate) async fn default_code_folder(db: &sqlx::PgPool, user_id: Uuid) -> Result<Uuid> {
    let email: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
        .bind(user_id).fetch_optional(db).await?;
    let mut segs = user_folder_segments(email.as_deref(), user_id);
    segs.push("Code".to_string());
    let segs_ref: Vec<&str> = segs.iter().map(String::as_str).collect();
    ensure_folder_path(db, user_id, &segs_ref).await
}

async fn list_folders(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
) -> Result<Json<Value>> {
    let rows = sqlx::query_as::<_, (Uuid, String, Option<Uuid>, i32, chrono::DateTime<chrono::Utc>)>(
        "SELECT id, name, parent_folder_id, position, created_at FROM kg_folders WHERE user_id=$1 ORDER BY position, name"
    ).bind(claims.sub).fetch_all(&state.db).await?;

    // How many graphs a folder holds is answered HERE, in one GROUP BY, rather
    // than in the browser. The UI used to count client-side over
    // `GET /kg/compilations`, which serves the 20 newest by default — so every
    // folder whose graphs were older than that window reported "0 graphs", and
    // the number also moved while you typed in the search box.
    //
    // Counted with the SAME visibility rule as `list` (clearance cap, grants,
    // Codebase access, KB-scope). The old GROUP BY counted every compilation of
    // the owner, so a folder card said "7 graphs" while the folder listed 3 -
    // and a KB-scoped colleague token learned the size of graphs it may not see.
    let (clearance_rank, rank_capped) = clearance_rank_with_cap(&state.db, &claims).await;
    let scope = api_key_scope(&state.db, &claims).await;
    // Freigabeklasse (Migration 089, $6): auch die Ordnerzaehlung muss die
    // Wissensbasen der Klasse mitzaehlen, sonst zeigt der Ordner weniger Graphen
    // an, als er dem Token wirklich oeffnet. (Keine SQL-Kommentare in dieser
    // Abfrage: die Zeilenfortsetzung macht daraus EINE Zeile.)
    let class_ids: Vec<Uuid> = api_key_class_scope(&state.db, &claims).await.unwrap_or_default();
    let visible: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT c.id, c.folder_id FROM compilations c \
         LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id \
         WHERE c.user_id = $1 AND c.folder_id IS NOT NULL AND COALESCE(c.is_system, false) = false \
           AND (cl.rank <= $2 \
                OR (c.classification_level_id IS NULL AND NOT $3) \
                OR EXISTS (SELECT 1 FROM api_key_grants g \
                           WHERE g.api_key_id = $4 AND g.compilation_id = c.id \
                             AND (g.granted_rank IS NULL \
                                  OR c.classification_level_id IS NULL \
                                  OR g.granted_rank >= cl.rank)) \
                OR c.id = ANY($6::uuid[])) \
           AND ($5 OR c.type::text <> 'CODE')"
    ).bind(claims.sub).bind(clearance_rank).bind(rank_capped).bind(claims.api_key_id)
     .bind(claims.code_access).bind(&class_ids)
     .fetch_all(&state.db).await?;
    let mut direct: std::collections::HashMap<Uuid, i64> = std::collections::HashMap::new();
    for (id, fid) in visible {
        if let Some(set) = &scope { if !set.contains(&id) { continue; } }
        if let Some(f) = fid { *direct.entry(f).or_insert(0) += 1; }
    }

    let mut children: std::collections::HashMap<Uuid, Vec<Uuid>> = std::collections::HashMap::new();
    for (id, _, parent, _, _) in &rows {
        if let Some(p) = parent { children.entry(*p).or_default().push(*id); }
    }

    /// Graphs in this folder plus everything below it. Iterative with a visited
    /// set: a folder tree that already contains a cycle (possible — the cycle
    /// check on re-parenting is newer than the data) must not hang the request.
    fn subtree_total(
        root: Uuid,
        children: &std::collections::HashMap<Uuid, Vec<Uuid>>,
        direct: &std::collections::HashMap<Uuid, i64>,
    ) -> i64 {
        let mut total = 0i64;
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) { continue; }
            total += direct.get(&id).copied().unwrap_or(0);
            if let Some(kids) = children.get(&id) { stack.extend(kids.iter().copied()); }
        }
        total
    }

    let folders: Vec<Value> = rows.iter().map(|(id, name, parent, pos, created)| {
        json!({
            "id": id, "name": name, "parentFolderId": parent,
            "position": pos, "createdAt": created,
            "compilationCount": direct.get(id).copied().unwrap_or(0),
            "totalCompilationCount": subtree_total(*id, &children, &direct),
        })
    }).collect();
    Ok(Json(json!({ "folders": folders })))
}

async fn create_folder(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<CreateFolder>,
) -> Result<Json<Value>> {
    deny_scoped_folder_write(&state.db, &claims).await?;
    if req.name.trim().is_empty() {
        return Err(AppError::BadRequest("Folder name required".into()));
    }
    if let Some(parent) = req.parent_folder_id {
        folder_owned(&state.db, claims.sub, parent).await?;
    }
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO kg_folders (id, user_id, name, parent_folder_id) VALUES ($1, $2, $3, $4)")
        .bind(id).bind(claims.sub).bind(req.name.trim()).bind(req.parent_folder_id)
        .execute(&state.db).await?;
    Ok(Json(json!({ "id": id, "name": req.name })))
}

async fn update_folder(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateFolder>,
) -> Result<Json<Value>> {
    deny_scoped_folder_write(&state.db, &claims).await?;
    folder_owned(&state.db, claims.sub, id).await?;
    // Re-parenting: the new parent must be ours, and must not be the folder
    // itself or anything below it — otherwise the subtree detaches from the
    // root and vanishes from the tree view while still holding graphs.
    if let Some(Some(parent)) = req.parent_folder_id {
        folder_owned(&state.db, claims.sub, parent).await?;
        if parent == id || is_descendant(&state.db, claims.sub, parent, id).await? {
            return Err(AppError::BadRequest(
                "A folder cannot be moved into itself or its own subtree".into(),
            ));
        }
    }
    sqlx::query(
        "UPDATE kg_folders \
         SET name = COALESCE($1, name), \
             parent_folder_id = CASE WHEN $2::boolean THEN $3 ELSE parent_folder_id END, \
             updated_at = NOW() \
         WHERE id = $4 AND user_id = $5"
    )
    .bind(req.name)
    .bind(req.parent_folder_id.is_some())
    .bind(req.parent_folder_id.unwrap_or(None))
    .bind(id)
    .bind(claims.sub)
    .execute(&state.db).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_folder(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    deny_scoped_folder_write(&state.db, &claims).await?;
    folder_owned(&state.db, claims.sub, id).await?;
    // Contents move UP to the parent — what the UI has always promised
    // ("Delete folder (contents move up)"). Leaning on the FK's ON DELETE SET
    // NULL instead would dump every graph AND every subfolder into the root.
    let parent = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT parent_folder_id FROM kg_folders WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?.flatten();

    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE compilations SET folder_id=$1, updated_at=NOW() WHERE folder_id=$2 AND user_id=$3")
        .bind(parent).bind(id).bind(claims.sub).execute(&mut *tx).await?;
    sqlx::query("UPDATE kg_folders SET parent_folder_id=$1, updated_at=NOW() WHERE parent_folder_id=$2 AND user_id=$3")
        .bind(parent).bind(id).bind(claims.sub).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM kg_folders WHERE id=$1 AND user_id=$2")
        .bind(id).bind(claims.sub).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({ "ok": true, "movedTo": parent })))
}

async fn move_compilation_to_folder(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(compilation_id): Path<Uuid>,
    Json(req): Json<MoveToFolder>,
) -> Result<Json<Value>> {
    deny_scoped_folder_write(&state.db, &claims).await?;
    if let Some(folder_id) = req.folder_id {
        folder_owned(&state.db, claims.sub, folder_id).await?;
    }
    let res = sqlx::query("UPDATE compilations SET folder_id=$1, updated_at=NOW() WHERE id=$2 AND user_id=$3")
        .bind(req.folder_id).bind(compilation_id).bind(claims.sub)
        .execute(&state.db).await?;
    // 0 rows means the compilation is not ours. Answering 200 here is what let
    // callers (Anvil files every new KB this way) believe a move succeeded when
    // nothing happened.
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Json(json!({ "ok": true, "compilationId": compilation_id, "folderId": req.folder_id })))
}

// ── neo4rs helpers ────────────────────────────────────────────────────────────

/// Extract all properties from a Node using its public key-iteration API.
/// Each property is fetched as a `serde_json::Value` (works because BoltType
/// implements serde::Deserialize into Value for all primitive/container types).
fn node_props(n: &Node) -> Map<String, Value> {
    n.keys()
        .into_iter()
        .map(|k| {
            let v: Value = n.get::<Value>(k).unwrap_or(Value::Null);
            (k.to_string(), v)
        })
        .collect()
}

/// Extract all properties from a Relation using its public key-iteration API.
fn rel_props(r: &Relation) -> Map<String, Value> {
    r.keys()
        .into_iter()
        .map(|k| {
            let v: Value = r.get::<Value>(k).unwrap_or(Value::Null);
            (k.to_string(), v)
        })
        .collect()
}

/// Serialize a Node into the canonical graph node shape:
/// `{ "id": "...", "label": "...", "type": "...", "properties": {...} }`
fn node_to_json(n: &Node) -> Value {
    let props = node_props(n);
    let label = props.get("name")
        .or_else(|| props.get("label"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let node_type = n.labels().first().copied().unwrap_or("Unknown").to_string();
    // B2: surface community/centrality/god-node as top-level keys (like edge
    // `confidence`) so the canvas can colour by community + highlight god nodes
    // without digging into `properties`. Absent until communities are computed.
    let community = props.get("_community").and_then(|v| v.as_i64());
    let centrality = props.get("_centrality").and_then(|v| v.as_i64());
    let god_node = props.get("_god_node").and_then(|v| v.as_bool());
    json!({
        "id":         n.id().to_string(),
        "label":      label,
        "type":       node_type,
        "community":  community,
        "centrality": centrality,
        "godNode":    god_node,
        "properties": props,
    })
}

/// Serialize a Relation into the canonical graph edge shape:
/// `{ "source": "...", "target": "...", "type": "...", "confidence": 0..1|null,
///    "properties": {...} }`
///
/// A4: `confidence` (written by KEX relex on every edge) is surfaced as a
/// top-level key so the graph UI can encode it directly (edge opacity/width) and
/// the node drawer can show it per-connection — without having to dig into
/// `properties`. Still also present inside `properties` for completeness.
fn relation_to_json(r: &Relation) -> Value {
    let props = rel_props(r);
    let confidence = props.get("confidence").and_then(|v| v.as_f64());
    json!({
        "source":     r.start_node_id().to_string(),
        "target":     r.end_node_id().to_string(),
        "type":       r.typ(),
        "confidence": confidence,
        "properties": props,
    })
}

// ── P2a — grounded nodes: entity URI -> grounding chunks ──────────────────────
//
// KEX now writes each chunk's `entity_uris` (the graph URIs of the entities it
// grounds — see migration 060) alongside the legacy name-based `entity_mentions`.
// This lets any entity read path answer "show me the source text" precisely,
// instead of a lossy name/ILIKE search.

/// Fetch up to 3 grounding chunks whose `entity_uris` overlaps the given entity
/// uri (or a FUSE-merged member's uri, via `SIMILAR_TO` — checked defensively;
/// no merge pass writes that edge today, so this is a no-op until one does).
/// Returns `[{id, snippet, sourceDocumentId, jobId, createdAt}]`, newest first.
pub(crate) async fn fetch_grounding_chunks(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    uri: &str,
) -> Vec<Value> {
    // KB boundary: an entity that exists in several knowledge bases shares ONE uri,
    // so `entity_uris && $2` alone hands a KB-scoped token the verbatim source text
    // of the OTHER knowledge bases' chunks. Same job allow-list as every chunk read
    // (`None` = unrestricted, empty = nothing).
    let job_scope: Option<Vec<Uuid>> = api_key_scoped_jobs(&state.db, claims).await
        .map(|jobs| jobs.iter().filter_map(|j| Uuid::parse_str(j).ok()).collect());
    if matches!(&job_scope, Some(jobs) if jobs.is_empty()) { return Vec::new(); }
    let mut uris = vec![uri.to_string()];
    if let Ok(mut stream) = state.neo.execute(
        neo_query("MATCH (m)-[:SIMILAR_TO]->(n {uri: $uri}) RETURN DISTINCT m.uri AS u")
            .param("uri", uri.to_string()),
    ).await {
        while let Ok(Some(row)) = stream.next().await {
            if let Ok(u) = row.get::<String>("u") {
                if !uris.contains(&u) { uris.push(u); }
            }
        }
    }

    let rows: Vec<(Uuid, String, Option<Uuid>, Option<Uuid>, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as(
            "SELECT id, content, source_document_id, job_id, created_at
               FROM text_chunks
              WHERE user_id = $1 AND entity_uris && $2
                AND ($3::uuid[] IS NULL OR job_id = ANY($3))
              ORDER BY created_at DESC LIMIT 3"
        )
        .bind(claims.sub)
        .bind(&uris)
        .bind(&job_scope)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

    rows.into_iter()
        .map(|(id, content, source_document_id, job_id, created_at)| {
            grounding_chunk_to_json(id, &content, source_document_id, job_id, created_at)
        })
        .collect()
}

/// Pure shape helper: one `text_chunks` row -> the `groundingChunks` entry JSON.
/// Factored out of `fetch_grounding_chunks` so the snippet-truncation + key
/// shape is unit-testable without a database.
fn grounding_chunk_to_json(
    id: Uuid,
    content: &str,
    source_document_id: Option<Uuid>,
    job_id: Option<Uuid>,
    created_at: chrono::DateTime<chrono::Utc>,
) -> Value {
    let snippet: String = content.chars().take(300).collect();
    json!({
        "id": id,
        "snippet": snippet,
        "sourceDocumentId": source_document_id,
        "jobId": job_id,
        "createdAt": created_at,
    })
}

/// Resolve the graph `uri` of the canonical (highest-degree) node matching
/// `name` for `user_id` — used by dossier reads, which only carry a name/
/// dossier-key (not the graph uri) today.
pub(crate) async fn resolve_graph_uri(
    state: &Arc<crate::models::AppState>,
    user_id: Uuid,
    name: &str,
) -> Option<String> {
    let cypher = "MATCH (n {name: $name}) WHERE n._owner = $uid OR n.user_id = $uid \
                  OPTIONAL MATCH (n)--() \
                  WITH n, count(*) AS degree ORDER BY degree DESC, id(n) ASC \
                  RETURN n.uri AS uri LIMIT 1";
    let mut stream = state.neo.execute(
        neo_query(cypher).param("name", name.to_string()).param("uid", user_id.to_string())
    ).await.ok()?;
    let row = stream.next().await.ok()??;
    row.get::<String>("uri").ok()
}

/// Compute live node + edge counts directly from Neo4j for a compilation.
///
/// Scoping rules:
/// - If `source_job_ids` is non-empty: count nodes whose `_source_job` is in
///   the set, and relationships whose start node's `_source_job` is in the set.
/// - If `source_job_ids` is empty (default compilation): count all nodes
///   owned by the user (treats the default as "the user's full graph").
///
/// On any Neo4j error, returns `(0, 0)` and the caller falls back to the
/// postgres-stored counts (graceful degradation).
///
/// UUIDs are passed as `Vec<String>` because the Neo4j Bolt protocol has no
/// native UUID type — `kg_builder.py` writes them as strings.
pub(crate) async fn live_counts(
    neo: &neo4rs::Graph,
    source_job_ids: &[Uuid],
) -> (i64, i64) {
    // A knowledge base IS its source jobs — including when it has none. The empty
    // case used to fall back to `n._owner = $uid`, i.e. the owner's ENTIRE graph
    // (see neo4j::job_scope for what that leaked).
    let job_strs: Vec<String> = source_job_ids.iter().map(|u| u.to_string()).collect();
    let scope = crate::services::neo4j::job_scope("n", "jobIds");
    let node_cypher = format!("MATCH (n) WHERE {scope} RETURN count(n) AS c");
    let edge_cypher = format!("MATCH (n)-[r]->() WHERE {scope} RETURN count(r) AS c");

    let nodes = match neo.execute(neo_query(&node_cypher).param("jobIds", job_strs.clone())).await {
        Ok(mut s) => match s.next().await {
            Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0),
            _ => 0,
        },
        Err(_) => 0,
    };
    let edges = match neo.execute(neo_query(&edge_cypher).param("jobIds", job_strs)).await {
        Ok(mut s) => match s.next().await {
            Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0),
            _ => 0,
        },
        Err(_) => 0,
    };
    (nodes, edges)
}

/// PURE: the parameter of [`live_counts_batch`]: each job id (as the string Neo4j
/// stores) mapped to the compilations whose `source_job_ids` list it, each once, in
/// input order. Compilations without jobs map nothing and so stay empty.
fn job_compilations(comps: &[(Uuid, Vec<Uuid>)]) -> std::collections::HashMap<String, Vec<String>> {
    let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (id, jobs) in comps {
        let cid = id.to_string();
        for job in jobs {
            let entry = map.entry(job.to_string()).or_default();
            if !entry.contains(&cid) {
                entry.push(cid.clone());
            }
        }
    }
    map
}

/// PURE: fold the `(compilation id, nodes, edges)` rows of [`live_counts_batch`] into
/// a map. A compilation without a row has no node in the graph.
fn counts_by_compilation(
    rows: impl IntoIterator<Item = (String, i64, i64)>,
) -> std::collections::HashMap<Uuid, (i64, i64)> {
    rows.into_iter()
        .filter_map(|(cid, n, e)| Uuid::parse_str(&cid).ok().map(|id| (id, (n, e))))
        .collect()
}

/// [`live_counts`] for MANY compilations in one round trip and ONE pass over the
/// graph. Per row, the list endpoint used to run two full-graph counts in series
/// (about 50 ms per knowledge base: 12 to 15 s for 260 on Asgard, E2E 2026-10-04).
///
/// Same numbers, same scoping (`neo4j::job_scope`): a node belongs to a compilation
/// when any of its jobs is in the compilation's set, counted once however many of
/// its jobs match; edges are the relationships starting at such a node (its
/// outgoing degree), as `MATCH (n)-[r]->()` counted them. Compilations missing from
/// the result have no node. `Err` on any Neo4j failure; the caller then falls back
/// to the stored counts, as it did per row.
pub(crate) async fn live_counts_batch(
    neo: &neo4rs::Graph,
    comps: &[(Uuid, Vec<Uuid>)],
) -> std::result::Result<std::collections::HashMap<Uuid, (i64, i64)>, neo4rs::Error> {
    let job_comps = job_compilations(comps);
    if job_comps.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let cypher = format!(
        "MATCH (n) UNWIND {} AS j \
         UNWIND coalesce($jobComps[toString(j)], []) AS cid \
         WITH DISTINCT n, cid \
         RETURN cid, count(n) AS nodes, sum(size([(n)-->() | 1])) AS edges",
        crate::services::neo4j::source_jobs_expr("n")
    );
    let mut stream = neo.execute(neo_query(&cypher).param("jobComps", job_comps)).await?;
    let mut rows = Vec::new();
    while let Some(row) = stream.next().await? {
        rows.push((
            row.get::<String>("cid").unwrap_or_default(),
            row.get::<i64>("nodes").unwrap_or(0),
            row.get::<i64>("edges").unwrap_or(0),
        ));
    }
    Ok(counts_by_compilation(rows))
}

async fn list(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Value>> {
    let (clearance_rank, rank_capped) = clearance_rank_with_cap(&state.db, &claims).await;
    // KB-scoped tokens see only their assigned knowledge base(s) — plus die
    // Wissensbasen ihrer Freigabeklasse (Migration 089), die hier als $10 auch in
    // die Sicht-SQL muss, weil sie keinen expliziten Level tragen muessen.
    let scope = api_key_scope(&state.db, &claims).await;
    let scope_ids: Option<Vec<Uuid>> = scope.as_ref().map(|s| s.iter().copied().collect());
    let class_ids: Vec<Uuid> = api_key_class_scope(&state.db, &claims).await.unwrap_or_default();
    // Default 100 (was 20): every list consumer - folder view, FUSE picker, MCP
    // list_graphs - read the 20 newest and silently dropped the rest.
    let limit  = q.limit.unwrap_or(100).min(500);
    let offset = q.offset.unwrap_or(0);
    // Global KB search: a non-blank `q` overrides the folder filter entirely.
    let name_filter: Option<String> = q.q.as_ref()
        .map(|s| s.trim()).filter(|s| !s.is_empty()).map(escape_like);
    let folder_filter: Option<String> = if name_filter.is_some() { None } else {
        q.folder_id.as_ref().map(|f| f.trim().to_string()).filter(|f| !f.is_empty())
    };
    let type_filter: Option<String> = q.comp_type.as_ref()
        .map(|t| t.trim().to_uppercase()).filter(|t| !t.is_empty());
    // Visibility, per row:
    //   - classified within clearance (cl.rank <= $2), OR
    //   - unclassified — but ONLY for uncapped requests ($5): a rank-limited
    //     token must not enumerate the owner's unclassified graphs, OR
    //   - explicitly granted to the API key used ($6) at a sufficient
    //     granted_rank (NULL grant = full access to that graph). This keeps
    //     granted graphs (e.g. embed/colleague tokens) listable even when the
    //     cap would otherwise hide them.
    let rows = sqlx::query_as::<_, (
        Uuid, String, Option<String>, String, Vec<Uuid>, Option<i32>, Option<i32>,
        Option<Uuid>, chrono::DateTime<chrono::Utc>, Option<Uuid>,
        String, Option<Uuid>, Option<chrono::DateTime<chrono::Utc>>, i32, bool, bool,
    )>(
        "SELECT c.id, c.name, c.description, c.classification,
                COALESCE(c.source_job_ids, '{}'::uuid[]),
                c.node_count, c.edge_count, c.folder_id, c.created_at,
                c.classification_level_id,
                c.type::text, c.wiki_source_compilation_id, c.last_distill_at, c.page_count,
                COALESCE(c.is_system, false), c.embed_public
         FROM compilations c
         LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.user_id = $1
           AND (cl.rank <= $2
                OR (c.classification_level_id IS NULL AND NOT $5)
                OR EXISTS (SELECT 1 FROM api_key_grants g
                           WHERE g.api_key_id = $6 AND g.compilation_id = c.id
                             AND (g.granted_rank IS NULL
                                  OR c.classification_level_id IS NULL
                                  OR g.granted_rank >= cl.rank))
                -- Freigabeklasse (089): ohne diese Zeile faellt eine Wissensbasis
                -- der Klasse hier heraus, sobald das Token in seiner Freigabestufe
                -- gedeckelt ist und sie keinen expliziten Level traegt.
                OR c.id = ANY($11::uuid[]))
           -- Codebase access off (migration 078): CODE knowledge bases are invisible.
           AND ($7 OR c.type::text <> 'CODE')
           AND ($8::text IS NULL
                OR ($8::text = 'root' AND c.folder_id IS NULL)
                OR c.folder_id::text = $8::text)
           AND ($9::text IS NULL OR c.type::text = $9::text)
           AND ($10::text IS NULL OR c.name ILIKE '%' || $10::text || '%')
           -- KB scope IN the query: filtering the page afterwards hid every
           -- granted graph older than the LIMIT newest ones of the account (a
           -- colleague with 163 grants listed 29) and broke offset/total.
           AND ($12::uuid[] IS NULL OR c.id = ANY($12))
         ORDER BY c.created_at DESC LIMIT $3 OFFSET $4"
    ).bind(claims.sub).bind(clearance_rank).bind(limit).bind(offset)
     .bind(rank_capped).bind(claims.api_key_id).bind(claims.code_access)
     .bind(folder_filter.as_deref()).bind(type_filter.as_deref())
     .bind(name_filter.as_deref()).bind(&class_ids).bind(&scope_ids)
     .fetch_all(&state.db).await?;

    // Sqlx's tuple FromRow tops out at 16 elements (see get_one's comment below for
    // the same constraint) — privacyMode is fetched via one small batched query
    // instead of growing the tuple past the limit.
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let privacy_rows: Vec<(Uuid, String)> = if ids.is_empty() {
        vec![]
    } else {
        sqlx::query_as("SELECT id, privacy_mode FROM compilations WHERE id = ANY($1)")
            .bind(&ids).fetch_all(&state.db).await.unwrap_or_default()
    };
    let privacy_map: std::collections::HashMap<Uuid, String> = privacy_rows.into_iter().collect();

    // Live counts for the whole page in ONE Neo4j query (was two per row, in series).
    let count_scope: Vec<(Uuid, Vec<Uuid>)> = rows
        .iter()
        .map(|r| (r.0, r.4.clone()))
        .collect();
    let live = live_counts_batch(&state.neo, &count_scope).await.unwrap_or_else(|e| {
        tracing::warn!("kg list: live counts unavailable, using stored counts: {e}");
        Default::default()
    });

    let mut comps: Vec<Value> = Vec::with_capacity(rows.len());
    for (id, n, d, cls, sji, nc, ec, fid, c, clid, ctype, wiki_src, last_distill, page_count, is_system, embed_public) in rows {
        let privacy_mode = privacy_map.get(&id).cloned().unwrap_or_else(|| "open".to_string());
        let stored_nc = nc.unwrap_or(0);
        let stored_ec = ec.unwrap_or(0);
        let (live_nodes, live_edges) = live.get(&id).copied().unwrap_or((0, 0));
        let final_nodes = if live_nodes > 0 { live_nodes as i32 } else { stored_nc };
        let final_edges = if live_edges > 0 { live_edges as i32 } else { stored_ec };
        comps.push(json!({
            "id": id, "name": n, "description": d, "classification": cls,
            "sourceJobIds": sji, "nodeCount": final_nodes, "edgeCount": final_edges,
            "folderId": fid, "createdAt": c,
            "classificationLevelId": clid,
            "type": ctype,
            "isSystem": is_system,
            "wikiSourceCompilationId": wiki_src,
            "lastDistillAt": last_distill,
            "pageCount": page_count,
            "embedPublic": embed_public,
            "privacyMode": privacy_mode,
        }));
    }

    // Real total across ALL of the user's visible compilations — the dashboard
    // was counting the returned page (length, capped at the default limit of 20).
    // Same WHERE clause as the page query, KB scope included ($9), so a scoped
    // token pages correctly too.
    let total: i64 = {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM compilations c
             LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id
             WHERE c.user_id = $1
               AND (cl.rank <= $2
                    OR (c.classification_level_id IS NULL AND NOT $3)
                    OR EXISTS (SELECT 1 FROM api_key_grants g
                               WHERE g.api_key_id = $4 AND g.compilation_id = c.id
                                 AND (g.granted_rank IS NULL
                                      OR c.classification_level_id IS NULL
                                      OR g.granted_rank >= cl.rank)))
               AND ($5 OR c.type::text <> 'CODE')
               AND ($6::text IS NULL
                    OR ($6::text = 'root' AND c.folder_id IS NULL)
                    OR c.folder_id::text = $6::text)
               AND ($7::text IS NULL OR c.type::text = $7::text)
               AND ($8::text IS NULL OR c.name ILIKE '%' || $8::text || '%')
               AND ($9::uuid[] IS NULL OR c.id = ANY($9))"
        ).bind(claims.sub).bind(clearance_rank).bind(rank_capped).bind(claims.api_key_id)
         .bind(claims.code_access).bind(folder_filter.as_deref()).bind(type_filter.as_deref())
         .bind(name_filter.as_deref()).bind(&scope_ids)
         .fetch_one(&state.db).await?
    };

    Ok(Json(json!({ "compilations": comps, "total": total })))
}

async fn create(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<CreateComp>,
) -> Result<Json<Value>> {
    // Normalise the requested compilation type. Anything other than an explicit
    // "WIKI" (case-insensitive) is treated as the default RAW.
    let comp_type = match req.comp_type.as_deref().map(|s| s.trim().to_uppercase()) {
        Some(ref t) if t == "WIKI" => "WIKI",
        Some(ref t) if t == "CODE" => "CODE",
        Some(ref t) if t == "RAW"  => "RAW",
        None                       => "RAW",
        Some(other) => {
            return Err(AppError::BadRequest(format!(
                "Invalid compilation type '{other}' (expected 'RAW', 'WIKI' or 'CODE')"
            )));
        }
    };
    // Who may create what: an owner anything; a KB-scoped token only a CODE knowledge
    // base, and only with Codebase access (see `create_permission`). The new CODE
    // graph is granted onto the creating key below, so the scoped agent that indexed
    // the repository can read it back at once.
    let scoped = api_key_scope(&state.db, &claims).await.is_some();
    if let Err(msg) = create_permission(scoped, claims.code_access, comp_type) {
        return Err(AppError::Forbidden(msg.into()));
    }

    // WIKI compilations must reference a RAW source compilation owned by the
    // same user. Validate before inserting so we never persist a dangling wiki.
    if comp_type == "WIKI" {
        let Some(src_id) = req.wiki_source_compilation_id else {
            return Err(AppError::BadRequest(
                "wikiSourceCompilationId is required for WIKI compilations".into()));
        };
        let src: Option<(String,)> = sqlx::query_as(
            "SELECT type::text FROM compilations WHERE id=$1 AND user_id=$2"
        ).bind(src_id).bind(claims.sub).fetch_optional(&state.db).await?;
        match src {
            None => return Err(AppError::BadRequest(
                "wikiSourceCompilationId does not reference a compilation you own".into())),
            Some((ref t,)) if t != "RAW" => return Err(AppError::BadRequest(
                "wikiSourceCompilationId must reference a RAW compilation".into())),
            _ => {}
        }
    } else if req.wiki_source_compilation_id.is_some() {
        return Err(AppError::BadRequest(
            "wikiSourceCompilationId is only valid for WIKI compilations".into()));
    }

    // Resolve the destination folder BEFORE the insert, so a bad path fails the
    // whole call instead of leaving an unfiled graph behind.
    let folder_id = match req.folder_path.as_ref() {
        Some(path) if !path.is_empty() => {
            let segs: Vec<&str> = path.iter().map(|s| s.as_str()).collect();
            Some(ensure_folder_path(&state.db, claims.sub, &segs).await?)
        }
        _ => match req.folder_id {
            Some(fid) => { folder_owned(&state.db, claims.sub, fid).await?; Some(fid) }
            // CODE compilations never sit at the KB-tree root by default.
            None if comp_type == "CODE" => Some(default_code_folder(&state.db, claims.sub).await?),
            None => None,
        },
    };

    // Enum-validated here rather than left to the DB CHECK, so a typo 400s with a readable
    // message instead of surfacing as a constraint violation.
    let privacy_mode = req.privacy_mode.as_deref().unwrap_or("open").to_string();
    if !matches!(privacy_mode.as_str(), "open" | "cloaked" | "local_only") {
        return Err(AppError::BadRequest(
            "privacyMode must be one of 'open', 'cloaked', 'local_only'".into()));
    }

    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO compilations
            (id, user_id, name, description, classification, source_job_ids, version,
             type, wiki_source_compilation_id, folder_id, privacy_mode)
         VALUES ($1,$2,$3,$4,$5,$6,1,$7::compilation_type,$8,$9,$10)"
    )
        .bind(id).bind(claims.sub).bind(&req.name).bind(&req.description)
        .bind(req.classification.unwrap_or_else(|| "INTERNAL".into()))
        .bind(req.source_job_ids.unwrap_or_default())
        .bind(comp_type)
        .bind(req.wiki_source_compilation_id)
        .bind(folder_id)
        .bind(&privacy_mode)
        .execute(&state.db).await?;
    // A KB-scoped token sees only its grants: without this row the CODE graph it just
    // created would be invisible to it, and the very next call (the manifest read of the
    // indexer) would 404. `granted_rank` NULL = the key's own clearance ceiling applies.
    if scoped {
        if let Some(key_id) = claims.api_key_id {
            sqlx::query(
                "INSERT INTO api_key_grants (api_key_id, compilation_id, granted_rank)
                 VALUES ($1, $2, NULL) ON CONFLICT DO NOTHING"
            ).bind(key_id).bind(id).execute(&state.db).await?;
        }
    }
    // `privacyMode` is echoed so a caller can tell whether this server honoured the field
    // (older builds silently ignore unknown keys and leave the graph "open").
    Ok(Json(json!({
        "id": id, "name": req.name, "type": comp_type,
        "folderId": folder_id, "privacyMode": privacy_mode,
    })))
}

/// May this caller create a compilation of `comp_type`? Pure so the rule is testable.
///
/// * Owner session / unscoped token: anything (a CODE graph still needs Codebase access).
/// * KB-scoped token: ONLY a CODE graph, and only with Codebase access. A colleague's
///   agent that indexes the repository it works in must be able to get its own code
///   graph without an administrator creating one first - that is what makes the
///   Codebase feature automatic for every token. Knowledge bases stay an owner action:
///   a scoped token writes knowledge into the KB(s) it was granted, never into new ones.
pub(crate) fn create_permission(
    scoped: bool,
    code_access: bool,
    comp_type: &str,
) -> std::result::Result<(), &'static str> {
    if comp_type == "CODE" && !code_access {
        return Err("This access token has Codebase access disabled - code knowledge bases cannot be created");
    }
    if scoped && comp_type != "CODE" {
        return Err("This access token is scoped to specific knowledge bases and cannot create new ones (a scoped token may only create CODE knowledge bases for the repositories it indexes)");
    }
    Ok(())
}

#[cfg(test)]
mod live_counts_batch_tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn u(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A fake graph: per node its job membership and its outgoing degree.
    fn fake_graph() -> Vec<(Vec<Uuid>, i64)> {
        vec![
            (vec![u(1)], 2),
            (vec![u(1), u(2)], 1),       // shared by two jobs
            (vec![u(2)], 0),
            (vec![u(3), u(3)], 4),       // duplicate membership entry
            (vec![u(4)], 3),             // job of nobody's compilation here
            (vec![], 5),                 // no membership at all
            (vec![u(2), u(3)], 1),
        ]
    }

    /// What `live_counts` returns for one compilation: nodes with any job in the
    /// set, and the sum of their outgoing degrees (`MATCH (n)-[r]->()`).
    fn per_row(graph: &[(Vec<Uuid>, i64)], jobs: &[Uuid]) -> (i64, i64) {
        graph
            .iter()
            .filter(|(sj, _)| sj.iter().any(|j| jobs.contains(j)))
            .fold((0, 0), |(n, e), (_, d)| (n + 1, e + d))
    }

    /// The batched Cypher, step by step: per node, the distinct compilations its jobs
    /// map to through `job_compilations`; count the node and its degree once for each.
    fn batched(graph: &[(Vec<Uuid>, i64)], comps: &[(Uuid, Vec<Uuid>)]) -> HashMap<Uuid, (i64, i64)> {
        let map = job_compilations(comps);
        let mut rows: HashMap<String, (i64, i64)> = HashMap::new();
        for (sj, deg) in graph {
            let cids: HashSet<&String> = sj
                .iter()
                .filter_map(|j| map.get(&j.to_string()))
                .flatten()
                .collect();
            for cid in cids {
                let r = rows.entry(cid.clone()).or_default();
                r.0 += 1;
                r.1 += deg;
            }
        }
        counts_by_compilation(rows.into_iter().map(|(c, (n, e))| (c, n, e)))
    }

    #[test]
    fn batched_counts_equal_the_per_row_counts() {
        let graph = fake_graph();
        let comps = vec![
            (u(100), vec![u(1)]),
            (u(101), vec![u(1), u(2)]),    // overlapping jobs: a node counts once
            (u(102), vec![u(2), u(3)]),
            (u(103), vec![]),              // a KB without jobs is empty, never the owner's graph
            (u(104), vec![u(999)]),        // job without any node
            (u(105), vec![u(3), u(1), u(2)]),
        ];
        let got = batched(&graph, &comps);
        for (id, jobs) in &comps {
            let want = per_row(&graph, jobs);
            assert_eq!(got.get(id).copied().unwrap_or((0, 0)), want, "compilation {id}");
        }
    }

    #[test]
    fn job_map_lists_each_compilation_once_per_job() {
        let comps = vec![(u(100), vec![u(1), u(1), u(2)]), (u(101), vec![u(2)]), (u(102), vec![])];
        let map = job_compilations(&comps);
        assert_eq!(map.len(), 2);
        assert_eq!(map[&u(1).to_string()], vec![u(100).to_string()]);
        assert_eq!(map[&u(2).to_string()], vec![u(100).to_string(), u(101).to_string()]);
    }

    #[test]
    fn rows_with_unknown_or_garbled_ids_are_ignored() {
        let got = counts_by_compilation(vec![
            (u(7).to_string(), 3, 4),
            ("not-a-uuid".to_string(), 9, 9),
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[&u(7)], (3, 4));
    }

    /// LIVE check against a real Neo4j (read only): the batched query must give every
    /// compilation exactly the numbers of the per-row `live_counts`, and it is timed.
    /// Compilations are built from the graph's real job ids (overlapping windows, an
    /// empty one, an unknown job).
    /// `GCTRL_TEST_NEO4J_URI=127.0.0.1:7687 GCTRL_TEST_NEO4J_PASSWORD=... cargo test
    ///  live_counts_batch_matches_live_counts_on_a_real_graph -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_counts_batch_matches_live_counts_on_a_real_graph() {
        let Ok(uri) = std::env::var("GCTRL_TEST_NEO4J_URI") else {
            eprintln!("GCTRL_TEST_NEO4J_URI not set, skipped");
            return;
        };
        let user = std::env::var("GCTRL_TEST_NEO4J_USER").unwrap_or_else(|_| "neo4j".into());
        let pass = std::env::var("GCTRL_TEST_NEO4J_PASSWORD").unwrap_or_default();
        let neo = neo4rs::Graph::new(&uri, &user, &pass).await.expect("neo4j");
        let mut s = neo
            .execute(neo_query(&format!(
                "MATCH (n) UNWIND {} AS j RETURN DISTINCT j ORDER BY j",
                crate::services::neo4j::source_jobs_expr("n")
            )))
            .await
            .expect("jobs");
        let mut jobs: Vec<Uuid> = Vec::new();
        while let Ok(Some(row)) = s.next().await {
            if let Some(j) = row.get::<String>("j").ok().and_then(|j| Uuid::parse_str(&j).ok()) {
                jobs.push(j);
            }
        }
        assert!(!jobs.is_empty(), "graph has no job membership to test with");
        let n_comps: usize = std::env::var("GCTRL_TEST_COMPILATIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(260);
        let mut comps: Vec<(Uuid, Vec<Uuid>)> = (0..n_comps.saturating_sub(2))
            .map(|i| {
                let start = (i * 7) % jobs.len();
                let len = 1 + i % 5;
                (Uuid::from_u128(i as u128 + 1), (0..len).map(|k| jobs[(start + k) % jobs.len()]).collect())
            })
            .collect();
        comps.push((Uuid::from_u128(900_001), vec![]));
        comps.push((Uuid::from_u128(900_002), vec![Uuid::from_u128(424242)]));

        let t = std::time::Instant::now();
        let mut serial = HashMap::new();
        for (id, sji) in &comps {
            serial.insert(*id, live_counts(&neo, sji).await);
        }
        let serial_time = t.elapsed();
        let t = std::time::Instant::now();
        let batch = live_counts_batch(&neo, &comps).await.expect("batched query failed");
        let batch_time = t.elapsed();
        eprintln!(
            "{} compilations over {} jobs: serial live_counts {serial_time:?}, batched {batch_time:?}",
            comps.len(),
            jobs.len()
        );
        let mut nonzero = 0;
        for (id, _) in &comps {
            let want = serial[id];
            assert_eq!(batch.get(id).copied().unwrap_or((0, 0)), want, "compilation {id}");
            if want.0 > 0 {
                nonzero += 1;
            }
        }
        assert!(nonzero > 0, "no compilation had any node, the comparison proves nothing");
    }
}

#[cfg(test)]
mod create_permission_tests {
    use super::create_permission;

    #[test]
    fn owner_creates_anything() {
        for t in ["RAW", "WIKI", "CODE"] {
            assert!(create_permission(false, true, t).is_ok(), "{t}");
        }
    }

    #[test]
    fn code_access_off_blocks_code_for_everyone() {
        assert!(create_permission(false, false, "CODE").is_err());
        assert!(create_permission(true, false, "CODE").is_err());
        // ...but an unscoped token without code access still creates knowledge bases.
        assert!(create_permission(false, false, "RAW").is_ok());
    }

    #[test]
    fn scoped_token_creates_only_code_graphs() {
        assert!(create_permission(true, true, "CODE").is_ok());
        assert!(create_permission(true, true, "RAW").is_err());
        assert!(create_permission(true, true, "WIKI").is_err());
    }
}

// Frontend KGDetailPage expects `{ compilation: ... }` wrapper with full row fields.
async fn get_one(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    // sqlx's tuple FromRow is only implemented up to 16 elements, so the WIKI
    // columns (type/wiki_source/last_distill/page_count) are fetched in a second
    // lightweight query rather than widening this tuple past the limit.
    let row = sqlx::query_as::<_, (
        Uuid, Uuid, String, Option<String>, String, Vec<Uuid>,
        i32, Option<String>, Option<String>, Option<chrono::DateTime<chrono::Utc>>,
        Option<i32>, Option<i32>, Option<Uuid>,
        chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>,
        Option<Uuid>,
    )>(
        "SELECT id, user_id, name, description, classification,
                COALESCE(source_job_ids, '{}'::uuid[]),
                version, cron_schedule, cron_mode, last_refresh_at,
                node_count, edge_count, folder_id,
                created_at, updated_at,
                classification_level_id
         FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)?;
    let (
        id, user_id, n, d, cls, sji,
        version, cron_schedule, cron_mode, last_refresh_at,
        nc, ec, fid, created_at, updated_at,
        clid,
    ) = row;

    let (ctype, wiki_src, last_distill, page_count, is_system, privacy_mode) = sqlx::query_as::<_, (
        String, Option<Uuid>, Option<chrono::DateTime<chrono::Utc>>, i32, bool, String,
    )>(
        "SELECT type::text, wiki_source_compilation_id, last_distill_at, page_count,
                COALESCE(is_system, false), privacy_mode
         FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_one(&state.db).await?;

    // Clearance check: if a classification level is assigned, verify the user
    // has sufficient clearance_rank to access this compilation.
    let classification_rank: Option<i32> = sqlx::query_scalar(
        "SELECT cl.rank FROM compilations c
         JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1"
    ).bind(id).fetch_optional(&state.db).await.ok().flatten();

    // Access gate, computed UNCONDITIONALLY (not just for classified graphs): a
    // DENIED request - outside a KB-scoped token's grant set, or a CODE graph on a
    // token with Codebase access off - returns i32::MIN here and must get a plain
    // NotFound, indistinguishable from a nonexistent id, before ANY metadata
    // (name, counts, type, privacy posture) leaves this handler. An unclassified
    // graph used to skip this branch entirely and hand the row straight back.
    let user_rank = effective_rank_for_compilation(&state.db, &claims, id).await;
    if user_rank == i32::MIN {
        return Err(AppError::NotFound);
    }
    if let Some(rank) = classification_rank {
        if user_rank < rank {
            return Err(AppError::Forbidden("Insufficient clearance for this compilation".into()));
        }
    }

    let stored_nc = nc.unwrap_or(0);
    let stored_ec = ec.unwrap_or(0);
    let (live_nodes, live_edges) = live_counts(&state.neo, &sji).await;
    let final_nodes = if live_nodes > 0 { live_nodes as i32 } else { stored_nc };
    let final_edges = if live_edges > 0 { live_edges as i32 } else { stored_ec };

    Ok(Json(json!({ "compilation": {
        "id": id,
        "userId": user_id,
        "name": n,
        "description": d,
        "classification": cls,
        "sourceJobIds": sji,
        "version": version,
        "cronSchedule": cron_schedule,
        "cronMode": cron_mode.unwrap_or_else(|| "incremental".into()),
        "lastRefreshAt": last_refresh_at,
        "nodeCount": final_nodes,
        "edgeCount": final_edges,
        // entityCount/duplicateCount/linkCount aren't tracked separately yet;
        // the frontend falls back to nodeCount when entityCount is 0.
        "entityCount": final_nodes,
        "duplicateCount": 0,
        "linkCount": 0,
        "folderId": fid,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "classificationLevelId": clid,
        "type": ctype,
        "isSystem": is_system,
        "wikiSourceCompilationId": wiki_src,
        "lastDistillAt": last_distill,
        "pageCount": page_count,
        "privacyMode": privacy_mode,
    } })))
}

async fn update(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<Value>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    enforce_code_capability(&state.db, &claims, id).await?;
    if let Some(name) = req.get("name").and_then(|v| v.as_str()) {
        sqlx::query("UPDATE compilations SET name=$1, updated_at=NOW() WHERE id=$2 AND user_id=$3")
            .bind(name).bind(id).bind(claims.sub).execute(&state.db).await?;
    }
    // Set the compilation's classification by level id (system OR custom level).
    // The legacy `classification` enum column is kept in sync from the level's
    // rank so older display paths stay coherent.
    if let Some(clid) = req.get("classificationLevelId").and_then(|v| v.as_str()).and_then(|s| s.parse::<Uuid>().ok()) {
        let rank: Option<i32> = sqlx::query_scalar("SELECT rank FROM classification_levels WHERE id=$1")
            .bind(clid).fetch_optional(&state.db).await.ok().flatten();
        let legacy = match rank.unwrap_or(0) {
            r if r <= 0   => "PUBLIC",
            r if r <= 100 => "INTERNAL",
            r if r <= 200 => "CONFIDENTIAL",
            _             => "RESTRICTED",
        };
        sqlx::query(
            "UPDATE compilations SET classification_level_id=$1, classification=$2, updated_at=NOW() WHERE id=$3 AND user_id=$4"
        ).bind(clid).bind(legacy).bind(id).bind(claims.sub).execute(&state.db).await?;
    }
    // Wave 2 — embed: toggle whether this compilation's PUBLIC-classified
    // content is servable via the unauthenticated /public/embed/:id/graph
    // route. Owner-only (WHERE user_id=$3) — and additionally restricted to a
    // real user session: an access token (even a KB-scoped write token) runs
    // under the owner's user_id, and exposing a KB to the anonymous internet
    // is too consequential to be flippable by a delegated key (bug-hunt W7).
    if let Some(enabled) = req.get("embedPublic").and_then(|v| v.as_bool()) {
        if claims.api_key_id.is_some() {
            return Err(AppError::Forbidden(
                "embedPublic can only be changed from a signed-in user session, not via an access token".into()));
        }
        sqlx::query("UPDATE compilations SET embed_public=$1, updated_at=NOW() WHERE id=$2 AND user_id=$3")
            .bind(enabled).bind(id).bind(claims.sub).execute(&state.db).await?;
    }
    // Private Memory: privacyMode ('open'|'cloaked'|'local_only'). Session-only
    // like embedPublic — a delegated access token (even an owner-scoped one)
    // must not be able to loosen or tighten a graph's privacy posture; only a
    // signed-in user session can. Enum-validated so a bad value 400s rather
    // than tripping the DB CHECK constraint.
    if let Some(mode) = req.get("privacyMode").and_then(|v| v.as_str()) {
        if claims.api_key_id.is_some() {
            return Err(AppError::Forbidden(
                "privacyMode can only be changed from a signed-in user session, not via an access token".into()));
        }
        if !matches!(mode, "open" | "cloaked" | "local_only") {
            return Err(AppError::BadRequest(
                "privacyMode must be one of 'open', 'cloaked', 'local_only'".into()));
        }
        sqlx::query("UPDATE compilations SET privacy_mode=$1, updated_at=NOW() WHERE id=$2 AND user_id=$3")
            .bind(mode).bind(id).bind(claims.sub).execute(&state.db).await?;
    }
    // Membership: a `sourceJobIds` SMALLER than the current list takes the
    // missing jobs out of this knowledge base through the shared unlink path
    // (last reference -> the job is removed everywhere; merged layer -> fusion
    // re-run). Ids that are NOT in the current list are ignored — linking
    // happens at ingest time, never by editing the list.
    let mut unlinked = 0usize;
    if let Some(ids) = req.get("sourceJobIds").and_then(|v| v.as_array()) {
        let wanted: std::collections::HashSet<Uuid> = ids.iter()
            .filter_map(|v| v.as_str().and_then(|s| s.parse::<Uuid>().ok()))
            .collect();
        let current: Vec<Uuid> = sqlx::query_scalar(
            "SELECT COALESCE(source_job_ids, '{}'::uuid[]) FROM compilations WHERE id=$1 AND user_id=$2"
        ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)?;
        for job_id in current.into_iter().filter(|j| !wanted.contains(j)) {
            crate::routes::kex::unlink_job_from_compilation(&state, &claims, job_id, id).await?;
            unlinked += 1;
        }
    }
    Ok(Json(json!({ "ok": true, "unlinked": unlinked })))
}

/// The jobs a compilation would take to the grave: its own `source_job_ids`
/// minus every job that ANY other compilation still references.
///
/// Nodes are URI-merged across jobs, so a job can feed several knowledge bases.
/// Subtracting the still-referenced ones is what makes deleting one knowledge
/// base safe for the others. Deliberately not filtered by user: if a row still
/// points at the job, the job stays, whoever owns it.
pub(crate) async fn orphaned_jobs(db: &sqlx::PgPool, compilation_id: Uuid) -> Vec<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT DISTINCT j FROM compilations c, unnest(c.source_job_ids) AS j WHERE c.id = $1
         EXCEPT
         SELECT DISTINCT j FROM compilations c, unnest(c.source_job_ids) AS j WHERE c.id <> $1"
    )
    .bind(compilation_id)
    .fetch_all(db)
    .await
    .unwrap_or_default()
}

/// Remove a compilation's graph footprint. Call BEFORE the Postgres row goes —
/// `source_job_ids` lives on that row and is the only path from a compilation to
/// its nodes.
///
/// Two halves, because the graph holds two kinds of node: the FUSE-merged
/// entities and the container node belong to this compilation alone and go
/// unconditionally; the raw entities are shared through jobs and only lose the
/// jobs nobody else claims.
pub(crate) async fn purge_compilation_graph(
    db: &sqlx::PgPool,
    neo: &neo4rs::Graph,
    compilation_id: Uuid,
) -> crate::services::neo4j::PurgeStats {
    let orphans = orphaned_jobs(db, compilation_id).await;
    let mut stats = crate::services::neo4j::purge_compilation(neo, compilation_id).await;
    let job_stats = crate::services::neo4j::purge_jobs(neo, &orphans).await;
    // Their rows stay as `completed`; without the flag the same document sent
    // again would "reuse" an extraction that has no graph any more.
    crate::services::source_docs::mark_graph_purged(db, &orphans).await;
    stats.nodes_deleted += job_stats.nodes_deleted;
    stats.rels_deleted += job_stats.rels_deleted;
    if stats.total() > 0 {
        tracing::info!(
            "purged compilation {compilation_id} from the graph: {} nodes, {} relationships \
             ({} orphaned jobs)",
            stats.nodes_deleted, stats.rels_deleted, orphans.len()
        );
    }
    stats
}

async fn delete_one(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    enforce_code_capability(&state.db, &claims, id).await?;
    // System compilations (e.g. the default "Knowledge Wiki") are non-deletable —
    // mirrors the canonical default ontology's 403 protection. Checking ownership
    // and the flag together means a non-owner still gets NotFound, not Forbidden.
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT is_system FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    match row {
        None => return Err(AppError::NotFound),
        Some((true,)) => return Err(AppError::Forbidden(
            "This is a system compilation and cannot be deleted".into())),
        Some((false,)) => {}
    }
    // Graph first: `source_job_ids` is on the row we are about to delete, and
    // without it nothing can ever find these nodes again.
    let purged = purge_compilation_graph(&state.db, &state.neo, id).await;
    sqlx::query("DELETE FROM compilations WHERE id=$1 AND user_id=$2").bind(id).bind(claims.sub).execute(&state.db).await?;
    Ok(Json(json!({
        "ok": true,
        "nodesDeleted": purged.nodes_deleted,
        "relationshipsDeleted": purged.rels_deleted,
    })))
}

async fn refresh(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    enforce_code_capability(&state.db, &claims, id).await?;
    sqlx::query("UPDATE users SET tokens_balance=tokens_balance-3 WHERE id=$1").bind(claims.sub).execute(&state.db).await?;
    let job_id = crate::routes::kex::enqueue_fuse_refresh(&state, claims.sub, claims.api_key_id, id).await?;
    Ok(Json(json!({ "jobId": job_id, "status": "pending" })))
}

// ── WIKI distillation ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct DistillReq { limit: Option<i64> }

/// POST /compilations/:id/distill
/// Distil a WIKI compilation into wiki pages by calling the FUSE service
/// synchronously. The compilation must exist, be owned by the caller, and be of
/// type WIKI. Returns FUSE's summary ({ pages_written, … }).
async fn distill(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<DistillReq>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    enforce_code_capability(&state.db, &claims, id).await?;
    // Verify ownership + type in one query (NotFound covers "not owned").
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT type::text FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    let Some((comp_type,)) = row else { return Err(AppError::NotFound); };
    if comp_type != "WIKI" {
        return Err(AppError::BadRequest(
            "Distillation is only valid for WIKI compilations".into()));
    }

    let limit = req.limit.unwrap_or(15).clamp(1, 100);
    // Per-user distill model + Ollama base + generation_* (Settings → AI Models /
    // Infra). Unset → FUSE uses its env defaults, so existing installs are
    // untouched. Internal HTTP hop to FUSE, so the runtime key may travel (D8).
    let fuse_url = format!("{}/distill", state.cfg.fuse_url);
    let client = reqwest::Client::new();
    let mut distill_payload = serde_json::json!({
        "compilation_id": id.to_string(),
        "user_id": claims.sub.to_string(),
        "limit": limit,
    });
    if let Some(map) = distill_payload.as_object_mut() {
        map.extend(crate::services::llm::distill_payload_fields(&state.db, claims.sub, true).await);
    }
    let resp = client
        .post(&fuse_url)
        .json(&distill_payload)
        // Distillation calls the LLM once per entity — give it room.
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("FUSE unreachable: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status.as_u16() == 400 {
            return Err(AppError::BadRequest(format!("FUSE rejected distill: {body}")));
        }
        return Err(AppError::Internal(format!("FUSE distill failed ({status}): {body}")));
    }

    let summary: Value = resp.json().await
        .map_err(|e| AppError::Internal(format!("FUSE response parse error: {e}")))?;

    let eff = effective_rank_for_compilation(&state.db, &claims, id).await;
    crate::services::audit::log_access(&state.db, &claims, "kg.distill",
        "compilation", &id.to_string(), eff, None, true, None).await;

    Ok(Json(summary))
}

/// POST /compilations/:id/communities
/// B2 — run community detection + centrality ("god nodes") over the compilation's
/// graph via FUSE, writing `_community`/`_centrality`/`_god_node` onto the nodes.
/// Owner + KB-write-scope guarded. Returns FUSE's cluster summary.
async fn communities(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    Ok(Json(communities_core(&state, &claims, id).await?))
}

/// Run community detection + centrality on a compilation via FUSE, writing
/// `_community`/`_centrality`/`_god_node` onto its nodes. Owner + KB-write-scope
/// gated. Shared by the REST handler and the agent tool.
pub(crate) async fn communities_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    id: Uuid,
) -> Result<Value> {
    enforce_kb_write_scope(&state.db, claims, id).await?;
    // Community detection WRITES `_community`/`_centrality`/`_god_node` onto the
    // graph's nodes - a mutation of a CODE knowledge base when the target is one.
    enforce_code_capability(&state.db, claims, id).await?;
    let row: Option<(Vec<Uuid>,)> = sqlx::query_as(
        "SELECT COALESCE(source_job_ids,'{}'::uuid[]) FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    let Some((job_ids,)) = row else { return Err(AppError::NotFound); };
    let job_strs: Vec<String> = job_ids.iter().map(|u| u.to_string()).collect();

    let fuse_url = format!("{}/communities", state.cfg.fuse_url);
    let resp = reqwest::Client::new()
        .post(&fuse_url)
        .json(&json!({
            "compilation_id": id.to_string(),
            "user_id": claims.sub.to_string(),
            "source_job_ids": job_strs,
        }))
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("FUSE unreachable: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!("FUSE communities failed ({status}): {body}")));
    }
    let summary: Value = resp.json().await
        .map_err(|e| AppError::Internal(format!("FUSE response parse error: {e}")))?;

    let eff = effective_rank_for_compilation(&state.db, claims, id).await;
    crate::services::audit::log_access(&state.db, claims, "kg.communities",
        "compilation", &id.to_string(), eff, None, true, None).await;
    Ok(summary)
}

/// Shared clearance gate for the WIKI read endpoints: a WIKI page is only
/// readable if the caller could read the compilation itself. Returns Ok(()) when
/// allowed, the appropriate error otherwise (NotFound when not owned, Forbidden
/// when clearance is insufficient).
async fn enforce_wiki_read(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    id: Uuid,
) -> Result<()> {
    let owned: Option<bool> = sqlx::query_scalar(
        "SELECT true FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    if owned.is_none() { return Err(AppError::NotFound); }

    let classification_rank: Option<i32> = sqlx::query_scalar(
        "SELECT cl.rank FROM compilations c
         JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1 AND c.user_id = $2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();
    if let Some(rank) = classification_rank {
        let eff = effective_rank_for_compilation(&state.db, claims, id).await;
        if eff < rank {
            return Err(AppError::Forbidden("Insufficient clearance for this compilation".into()));
        }
    }
    Ok(())
}

/// GET /compilations/:id/wiki  →  list this WIKI comp's pages (metadata only).
async fn list_wiki_pages(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    Ok(Json(list_wiki_pages_core(&state, &claims, id).await?))
}

/// Clearance-filtered wiki page index — shared by the REST handler and the agent
/// tool. Hides pages whose min_rank exceeds the caller's effective clearance.
pub(crate) async fn list_wiki_pages_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    id: Uuid,
) -> Result<Value> {
    enforce_wiki_read(state, claims, id).await?;
    let eff = effective_rank_for_compilation(&state.db, claims, id).await;
    let rows = sqlx::query_as::<_, (Uuid, String, String, String, Option<String>, i32, Vec<String>, chrono::DateTime<chrono::Utc>)>(
        "SELECT id, kind, slug, title, entity_uri, min_rank, class_labels, last_distilled_at
         FROM wiki_pages WHERE compilation_id=$1 AND min_rank <= $2 ORDER BY title"
    ).bind(id).bind(eff).fetch_all(&state.db).await?;
    let pages: Vec<Value> = rows.into_iter().map(|(pid, kind, slug, title, uri, min_rank, labels, last)| {
        json!({
            "id": pid, "kind": kind, "slug": slug, "title": title,
            "entityUri": uri, "minRank": min_rank, "classLabels": labels,
            "lastDistilledAt": last,
        })
    }).collect();
    Ok(json!({ "pages": pages }))
}

/// GET /compilations/:id/wiki/:slug  →  one full wiki page.
async fn get_wiki_page(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path((id, slug)): Path<(Uuid, String)>,
) -> Result<Json<Value>> {
    Ok(Json(get_wiki_page_core(&state, &claims, id, &slug).await?))
}

/// Clearance-gated single wiki page — shared by the REST handler and the agent
/// tool. Above-clearance pages return NotFound (never reveal they exist).
pub(crate) async fn get_wiki_page_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    id: Uuid,
    slug: &str,
) -> Result<Value> {
    enforce_wiki_read(state, claims, id).await?;
    let eff = effective_rank_for_compilation(&state.db, claims, id).await;
    let row = sqlx::query_as::<_, (String, String, String, String, Value, i32, i32, Vec<String>, chrono::DateTime<chrono::Utc>)>(
        "SELECT slug, title, kind, body_md, citations, version, min_rank, class_labels, last_distilled_at
         FROM wiki_pages WHERE compilation_id=$1 AND slug=$2 AND min_rank <= $3"
    ).bind(id).bind(slug).bind(eff).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)?;
    let (slug, title, kind, body_md, citations, version, min_rank, labels, last) = row;
    Ok(json!({
        "slug": slug, "title": title, "kind": kind,
        "bodyMd": body_md, "citations": citations,
        "version": version, "minRank": min_rank, "classLabels": labels,
        "lastDistilledAt": last,
    }))
}

/// Extract `[[Target]]` (or `[[Target|alias]]`) link targets from a markdown
/// body. Mirrors the distiller's wikilink regex without pulling in a regex dep.
fn extract_wikilink_targets(body: &str) -> Vec<String> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(close) = body[i + 2..].find("]]") {
                let inner = &body[i + 2..i + 2 + close];
                // Strip an optional |alias and skip nested brackets.
                if !inner.contains('[') {
                    let target = inner.split('|').next().unwrap_or("").trim();
                    if !target.is_empty() {
                        out.push(target.to_string());
                    }
                }
                i = i + 2 + close + 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Slugify mirroring the distiller's `slugify` (ASCII, lowercase, hyphenated) so
/// a `[[Title]]` link resolves to the same slug the distiller stored.
fn wiki_slugify(name: &str) -> String {
    let mut s = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            s.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            s.push('-');
            prev_dash = true;
        }
    }
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "entity".to_string() } else { s }
}

/// GET /compilations/:id/wiki-graph
/// The wiki rendered as a navigable graph: pages are nodes, validated
/// `[[wikilinks]]` are edges. Clearance-filtered identically to the page list —
/// a page above the caller's clearance is absent from the graph, and so are its
/// edges. Mirrors `get_graph`'s response shape so the force-graph renders it
/// unchanged.
async fn wiki_graph(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    enforce_wiki_read(&state, &claims, id).await?;
    let eff = effective_rank_for_compilation(&state.db, &claims, id).await;

    let rows = sqlx::query_as::<_, (String, String, String, String, i32)>(
        "SELECT slug, title, kind, body_md, min_rank
         FROM wiki_pages WHERE compilation_id=$1 AND min_rank <= $2 ORDER BY title"
    ).bind(id).bind(eff).fetch_all(&state.db).await?;

    // slug set + title→slug map so [[Title]] links resolve to visible pages only.
    use std::collections::{HashMap, HashSet};
    let visible: HashSet<String> = rows.iter().map(|(s, ..)| s.clone()).collect();
    let mut title_to_slug: HashMap<String, String> = HashMap::new();
    for (slug, title, ..) in &rows {
        title_to_slug.insert(title.to_lowercase(), slug.clone());
        title_to_slug.insert(wiki_slugify(title), slug.clone());
    }

    let nodes: Vec<Value> = rows.iter().map(|(slug, title, kind, _body, min_rank)| {
        json!({ "id": slug, "label": title, "kind": kind, "minRank": min_rank })
    }).collect();

    let mut seen_edges: HashSet<(String, String)> = HashSet::new();
    let mut edges: Vec<Value> = Vec::new();
    for (slug, _title, _kind, body, _r) in &rows {
        for target in extract_wikilink_targets(body) {
            // Resolve target → a visible page slug (by exact slug, title, or
            // slugified title). Links to hidden/absent pages are dropped.
            let tslug = if visible.contains(&target) {
                target.clone()
            } else if let Some(s) = title_to_slug.get(&target.to_lowercase()) {
                s.clone()
            } else if let Some(s) = title_to_slug.get(&wiki_slugify(&target)) {
                s.clone()
            } else {
                continue;
            };
            if &tslug == slug { continue; }
            let key = (slug.clone(), tslug.clone());
            if seen_edges.insert(key) {
                edges.push(json!({ "source": slug, "target": tslug, "rel": "LINKS_TO" }));
            }
        }
    }

    Ok(Json(json!({
        "nodes": nodes,
        "edges": edges,
        "nodeCount": nodes.len(),
        "edgeCount": edges.len(),
        "truncated": false,
    })))
}

// ── WIKI multi-source selection ────────────────────────────────────────────────
//
// A WIKI compilation distils from MULTIPLE RAW source graphs (the user picks
// them). Sources live in the `wiki_sources` link table; the legacy single-source
// column `wiki_source_compilation_id` is kept in sync as a back-compat mirror of
// the FIRST selected source so older read paths keep working.

#[derive(Deserialize)]
struct SetWikiSources {
    #[serde(rename = "sourceCompilationIds")] source_compilation_ids: Vec<Uuid>,
}

/// Verify the compilation exists, is owned by the caller, and is a WIKI.
/// Returns NotFound when not owned, BadRequest when it isn't a WIKI.
async fn ensure_owned_wiki(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    id: Uuid,
) -> Result<()> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT type::text FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    match row {
        None => Err(AppError::NotFound),
        Some((ref t,)) if t != "WIKI" => Err(AppError::BadRequest(
            "Wiki sources are only valid for WIKI compilations".into())),
        Some(_) => Ok(()),
    }
}

/// GET /compilations/:id/wiki/sources → the RAW source graphs feeding this wiki.
async fn get_wiki_sources(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    ensure_owned_wiki(&state, &claims, id).await?;

    let rows = sqlx::query_as::<_, (Uuid, String, Option<i32>, Option<i32>)>(
        "SELECT c.id, c.name, c.node_count, c.edge_count \
         FROM wiki_sources ws \
         JOIN compilations c ON c.id = ws.source_compilation_id \
         WHERE ws.wiki_compilation_id = $1 \
         ORDER BY c.name"
    ).bind(id).fetch_all(&state.db).await?;

    let sources: Vec<Value> = rows.into_iter().map(|(sid, name, nc, ec)| {
        json!({
            "id": sid, "name": name,
            "nodeCount": nc.unwrap_or(0), "edgeCount": ec.unwrap_or(0),
        })
    }).collect();
    Ok(Json(json!({ "sources": sources })))
}

/// PUT /compilations/:id/wiki/sources { sourceCompilationIds: [...] }
/// Replace the wiki's source set. Every id must be a RAW compilation owned by the
/// caller. Also mirrors the first source into the legacy single-source column.
async fn set_wiki_sources(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<SetWikiSources>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    // Repointing a wiki's source set rewrites what that knowledge base distils
    // from - gated like every other CODE-KB mutation (078). The sources
    // themselves must be RAW, so a CODE graph can never be pulled in as one.
    enforce_code_capability(&state.db, &claims, id).await?;
    ensure_owned_wiki(&state, &claims, id).await?;

    // Validate every source: must exist, be owned by this user, and be RAW.
    // A WIKI can't source from itself or another WIKI.
    for src_id in &req.source_compilation_ids {
        let src: Option<(String,)> = sqlx::query_as(
            "SELECT type::text FROM compilations WHERE id=$1 AND user_id=$2"
        ).bind(src_id).bind(claims.sub).fetch_optional(&state.db).await?;
        match src {
            None => return Err(AppError::BadRequest(format!(
                "source {src_id} is not a compilation you own"))),
            Some((ref t,)) if t != "RAW" => return Err(AppError::BadRequest(format!(
                "source {src_id} must be a RAW compilation"))),
            _ => {}
        }
    }

    // Replace the set atomically.
    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM wiki_sources WHERE wiki_compilation_id=$1")
        .bind(id).execute(&mut *tx).await?;
    for src_id in &req.source_compilation_ids {
        sqlx::query(
            "INSERT INTO wiki_sources (wiki_compilation_id, source_compilation_id) \
             VALUES ($1, $2) ON CONFLICT DO NOTHING"
        ).bind(id).bind(src_id).execute(&mut *tx).await?;
    }
    // Mirror the first source into the legacy single-source column for back-compat.
    let first = req.source_compilation_ids.first().copied();
    sqlx::query("UPDATE compilations SET wiki_source_compilation_id=$1, updated_at=NOW() WHERE id=$2")
        .bind(first).bind(id).execute(&mut *tx).await?;
    tx.commit().await?;

    Ok(Json(json!({ "ok": true, "sourceCount": req.source_compilation_ids.len() })))
}

// PUT /compilations/:id/schedule  →  update cron schedule + mode.
// Frontend ScheduleTab posts `{ schedule, mode }`; either may be null.
async fn set_schedule(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<Value>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    enforce_code_capability(&state.db, &claims, id).await?;
    let schedule = req.get("schedule")
        .and_then(|v| if v.is_null() { Some(None) } else { v.as_str().map(|s| Some(s.to_string())) })
        .unwrap_or(None);
    let mode = req.get("mode")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let result = sqlx::query(
        "UPDATE compilations
         SET cron_schedule = $1,
             cron_mode = COALESCE($2, cron_mode),
             updated_at = NOW()
         WHERE id = $3 AND user_id = $4"
    )
    .bind(schedule.as_deref())
    .bind(mode.as_deref())
    .bind(id)
    .bind(claims.sub)
    .execute(&state.db).await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Json(json!({ "ok": true })))
}

// GET /compilations/:id/audit  →  audit log entries scoped to this compilation.
// Frontend AuditTab expects `{ entries: [{ id, action, userId, timestamp, details }, ...] }`.
async fn get_audit(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    // Verify compilation belongs to this user (or user is admin) before exposing audit.
    let exists: Option<bool> = sqlx::query_scalar(
        "SELECT true FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    if exists.is_none() && claims.role != "admin" {
        return Err(AppError::NotFound);
    }

    let id_str = id.to_string();
    let rows = sqlx::query_as::<_, (
        Uuid, String, Option<Uuid>, Option<Value>, chrono::DateTime<chrono::Utc>
    )>(
        "SELECT id, action, user_id, details, created_at
         FROM audit_log
         WHERE resource_type = 'compilation' AND resource_id = $1
         ORDER BY created_at DESC LIMIT 200"
    ).bind(&id_str).fetch_all(&state.db).await?;

    let entries: Vec<Value> = rows.into_iter().map(|(eid, action, uid, details, created)| {
        // Render details as a short string for the table cell.
        let details_str = details
            .as_ref()
            .and_then(|v| if v.is_null() { None } else { Some(v.to_string()) });
        json!({
            "id": eid,
            "action": action,
            "userId": uid,
            "timestamp": created,
            "details": details_str,
        })
    }).collect();

    Ok(Json(json!({ "entries": entries })))
}

// Frontend KGDetailPage AclTab expects `{ acl: [{ userId, permission }, ...] }`.
async fn get_acl(
    Extension(_claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String)>(
        "SELECT id, user_id, permission FROM compilation_acl WHERE compilation_id=$1"
    ).bind(id).fetch_all(&state.db).await?;
    let acl: Vec<Value> = rows.into_iter()
        .map(|(_id, uid, perm)| json!({ "userId": uid, "permission": perm }))
        .collect();
    Ok(Json(json!({ "acl": acl })))
}

async fn set_acl(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<Value>,
) -> Result<Json<Value>> {
    enforce_kb_write_scope(&state.db, &claims, id).await?;
    // Migration 078 - Codebase access off: who may read a CODE knowledge base is
    // itself a code-KB mutation. Without this a no-code token could grant itself
    // (or anyone) access to the very graph its capability denies.
    enforce_code_capability(&state.db, &claims, id).await?;
    sqlx::query("DELETE FROM compilation_acl WHERE compilation_id=$1").bind(id).execute(&state.db).await?;
    if let Some(entries) = req.get("entries").and_then(|v| v.as_array()) {
        for e in entries {
            let uid: Uuid = serde_json::from_value(e["userId"].clone()).map_err(|_| AppError::BadRequest("Invalid userId".into()))?;
            let perm = e["permission"].as_str().unwrap_or("read");
            sqlx::query("INSERT INTO compilation_acl (id,compilation_id,user_id,permission,granted_by) VALUES (gen_random_uuid(),$1,$2,$3,$4)")
                .bind(id).bind(uid).bind(perm).bind(claims.sub).execute(&state.db).await?;
        }
    }
    Ok(Json(json!({ "ok": true })))
}

// ── Graph visualization endpoints ─────────────────────────────────────────────

#[derive(Deserialize)]
struct GraphQuery {
    limit:     Option<i64>,
    node_type: Option<String>,
}

/// GET /compilations/:id/graph
/// Returns a MEANINGFUL subset of the compilation's graph plus the TRUE totals.
///
/// The naive `MATCH (n) … RETURN n,r,m LIMIT $limit` returned an arbitrary
/// ≤N-row slice with no ordering, so an 8712-node graph and a 292-node graph
/// both rendered ~200 random nodes and looked identical. This handler instead:
///   1. counts the TRUE node/edge totals in scope (so the UI can show real size
///      + a `truncated` flag),
///   2. picks the top-`limit` nodes BY DEGREE (the connected core, not random
///      rows) and returns only the edges induced among those nodes,
/// while keeping all clearance/scoping logic intact.
async fn get_graph(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Query(q): Query<GraphQuery>,
) -> Result<Json<Value>> {
    // Verify the compilation belongs to this user AND fetch its source_job_ids.
    // KEX never writes a `compilation_id` property to nodes — it tags them
    // with `_owner` (user UUID) and `_source_job` (KEX job UUID). So the
    // graph for a compilation is the union of its source jobs' entities,
    // OR — for the seeded default compilation with no explicit sources —
    // every node owned by the user.
    let row: Option<(Vec<Uuid>,)> = sqlx::query_as(
        "SELECT COALESCE(source_job_ids, '{}'::uuid[])
         FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    let Some((source_job_ids,)) = row else { return Err(AppError::NotFound); };

    // Clearance check: if a classification level is assigned, verify the user
    // has sufficient clearance_rank to access this compilation's graph data.
    let classification_rank: Option<i32> = sqlx::query_scalar(
        "SELECT cl.rank FROM compilations c
         JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1 AND c.user_id = $2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();

    // Effective rank for THIS compilation (base clearance + any per-graph grant).
    let eff_rank = effective_rank_for_compilation(&state.db, &claims, id).await;
    if let Some(rank) = classification_rank {
        if eff_rank < rank {
            crate::services::audit::log_access(&state.db, &claims, "graph.read",
                "compilation", &id.to_string(), eff_rank, None, false,
                Some("insufficient clearance")).await;
            return Err(AppError::Forbidden("Insufficient clearance".into()));
        }
    }

    // Validate node_type before interpolating it into the Cypher string.
    // A malicious value like `Foo}) MATCH (n) DETACH DELETE n //` would
    // otherwise allow arbitrary Cypher injection via the label position.
    if let Some(ref nt) = q.node_type {
        if !is_valid_neo4j_label(nt) {
            return Err(AppError::BadRequest("Invalid node_type".into()));
        }
    }

    // Return the WHOLE graph by default (degree-ordered) so the explorer can show
    // every node — the client bounds what's drawn per viewport via zoom/pan and
    // the adaptive quality governor, not a server-side truncation. Default page
    // size stays 20000 (most graphs fit comfortably); the hard ceiling is raised
    // to 50000 (Wave 2) now that the canvas degrades render quality instead of
    // silently dropping data — only then does `truncated` flip true.
    let limit = q.limit.unwrap_or(20000).clamp(1, 50000);
    let user_id_str = claims.sub.to_string();
    let job_strs: Vec<String> = source_job_ids.iter().map(|u| u.to_string()).collect();

    // The WHERE clause is the compilation's source jobs, and ONLY those — an empty
    // job list matches nothing (neo4j::job_scope). It used to fall back to
    // `n._owner = $uid` for a compilation without source jobs, which showed the
    // owner's ENTIRE graph in every still-empty knowledge base.
    //
    // `NOT n:Compilation` excludes the structural FUSE metadata node (one per
    // compilation, no `name`, links to every member entity so it would otherwise
    // top the degree ranking). It is not a knowledge entity and must never show
    // in the explorer — including it made the "core" an empty unlabeled hub.
    let scope = format!(
        "{} AND NOT n:Compilation",
        crate::services::neo4j::job_scope("n", "jobIds"),
    );
    let label_pat = match &q.node_type {
        Some(label) => format!("(n:{label})"),
        None => "(n)".to_string(),
    };

    // ── True totals (scoped + clearance-filtered) ─────────────────────────────
    // nodeCount: nodes in scope the viewer may see.
    // edgeCount: relationships whose BOTH endpoints (and the edge) are in scope
    //            and visible — matches what the UI could ever render.
    let node_count_cypher = format!(
        "MATCH {label_pat} WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
         RETURN count(n) AS c"
    );
    let edge_count_cypher = format!(
        "MATCH {label_pat}-[r]->(m) \
         WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
           AND coalesce(m._min_rank,0) <= $rank AND coalesce(r._min_rank,0) <= $rank \
         RETURN count(r) AS c"
    );
    let node_count: i64 = match state.neo
        .execute(neo_query(&node_count_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", eff_rank as i64)).await
    {
        Ok(mut s) => match s.next().await { Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0), _ => 0 },
        Err(e) => return Err(AppError::Internal(e.to_string())),
    };
    let edge_count: i64 = match state.neo
        .execute(neo_query(&edge_count_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", eff_rank as i64)).await
    {
        Ok(mut s) => match s.next().await { Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0), _ => 0 },
        Err(e) => return Err(AppError::Internal(e.to_string())),
    };

    // ── Meaningful subset: top-N nodes BY DEGREE, then their induced edges ─────
    // Degree is computed over the FULL graph (all adjacent rels, clearance-gated)
    // so the most-connected entities — the graph's core — are chosen. We then
    // return only the edges whose BOTH endpoints are in that chosen set, so the
    // rendered subgraph is coherent instead of a random row slice.
    let core_cypher = format!(
        "MATCH {label_pat} WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
         OPTIONAL MATCH (n)-[rel]-(nb) \
           WHERE coalesce(rel._min_rank,0) <= $rank AND coalesce(nb._min_rank,0) <= $rank \
         WITH n, count(rel) AS deg \
         ORDER BY deg DESC \
         LIMIT $limit \
         RETURN n"
    );

    let mut core_stream = state.neo
        .execute(neo_query(&core_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", eff_rank as i64)
            .param("limit", limit))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let mut nodes: Vec<Value> = Vec::new();
    let mut core_ids: Vec<i64> = Vec::new();
    let mut seen_nodes: std::collections::HashSet<i64> = std::collections::HashSet::new();
    while let Ok(Some(row)) = core_stream.next().await {
        if let Ok(n) = row.get::<Node>("n") {
            if seen_nodes.insert(n.id()) {
                core_ids.push(n.id());
                nodes.push(node_to_json(&n));
            }
        }
    }

    // Induced edges: relationships among the chosen core nodes only. Match by the
    // Neo4j internal ids we just collected (id(a)/id(b)) so we never pull in a
    // node outside the subset. Clearance on the edge itself is still enforced.
    let mut edges: Vec<Value> = Vec::new();
    let mut seen_edges: std::collections::HashSet<i64> = std::collections::HashSet::new();
    if !core_ids.is_empty() {
        let edge_cypher =
            "MATCH (a)-[r]->(b) \
             WHERE id(a) IN $ids AND id(b) IN $ids AND coalesce(r._min_rank,0) <= $rank \
             RETURN r";
        let mut edge_stream = state.neo
            .execute(neo_query(edge_cypher)
                .param("ids", core_ids.clone())
                .param("rank", eff_rank as i64))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;
        while let Ok(Some(row)) = edge_stream.next().await {
            if let Ok(r) = row.get::<Relation>("r") {
                if seen_edges.insert(r.id()) {
                    edges.push(relation_to_json(&r));
                }
            }
        }
    }

    let truncated = (nodes.len() as i64) < node_count || (edges.len() as i64) < edge_count;

    crate::services::audit::log_access(&state.db, &claims, "graph.read",
        "compilation", &id.to_string(), eff_rank, None, true, None).await;
    Ok(Json(json!({
        "nodes": nodes,
        "edges": edges,
        "nodeCount": node_count,
        "edgeCount": edge_count,
        "truncated": truncated,
    })))
}

/// Public (unauthenticated) embed router — mounted OUTSIDE `require_auth` in
/// main.rs, alongside the other public routers. Every route here MUST itself
/// verify the resource opted into public embedding; there is no session/token
/// to lean on.
pub fn public_router() -> Router<Arc<crate::models::AppState>> {
    Router::new().route("/embed/:id/graph", get(public_get_graph))
}

/// GET /public/embed/:id/graph — serves a compilation's graph with NO auth,
/// ONLY when the owner has explicitly flipped `embed_public` on (Wave 2
/// embed). Clearance is hard-forced to rank 0 (PUBLIC-only) regardless of the
/// compilation's own classification, so a public embed link can never leak
/// INTERNAL/CONFIDENTIAL/RESTRICTED nodes or edges even if the compilation
/// itself is classified above PUBLIC. Reuses the same scope/label-pattern
/// Cypher shape as the authenticated `get_graph` above, just without any
/// per-user/per-token branching.
/// Strip internal bookkeeping fields from a node/edge JSON before serving it
/// to ANONYMOUS embed viewers: underscore-prefixed props carry the owner's
/// user UUID (`_owner`), internal job UUIDs (`_source_job`), and rank
/// metadata; `uri` embeds internal identifiers too. The authenticated graph
/// endpoint intentionally keeps them (the owner sees their own ids) — the
/// public one must not (bug-hunt W7).
fn redact_internal_props(mut v: Value) -> Value {
    if let Some(props) = v.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.retain(|k, _| !k.starts_with('_') && k != "uri");
    }
    v
}

async fn public_get_graph(
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Query(q): Query<GraphQuery>,
) -> Result<Json<Value>> {
    let row: Option<(Vec<Uuid>, Uuid, bool)> = sqlx::query_as(
        "SELECT COALESCE(source_job_ids, '{}'::uuid[]), user_id, embed_public
         FROM compilations WHERE id=$1"
    ).bind(id).fetch_optional(&state.db).await?;
    let Some((source_job_ids, owner_id, embed_public)) = row else { return Err(AppError::NotFound); };
    if !embed_public { return Err(AppError::NotFound); }

    if let Some(ref nt) = q.node_type {
        if !is_valid_neo4j_label(nt) {
            return Err(AppError::BadRequest("Invalid node_type".into()));
        }
    }

    const PUBLIC_RANK: i64 = 0;
    // Anonymous endpoint: keep the ceiling well below the authenticated 50k —
    // each request runs an OPTIONAL-MATCH degree computation over the scoped
    // subgraph, and there is no rate limiting in front of /public/* yet.
    let limit = q.limit.unwrap_or(5000).clamp(1, 10000);
    let user_id_str = owner_id.to_string();
    let job_strs: Vec<String> = source_job_ids.iter().map(|u| u.to_string()).collect();

    // Jobs only — see get_graph. An owner-wide fallback here would have been the
    // worst of the four: this endpoint is ANONYMOUS, so an embed-published empty
    // knowledge base would have put the owner's whole graph on the open internet.
    let scope = format!(
        "{} AND NOT n:Compilation",
        crate::services::neo4j::job_scope("n", "jobIds"),
    );
    let label_pat = match &q.node_type {
        Some(label) => format!("(n:{label})"),
        None => "(n)".to_string(),
    };

    let node_count_cypher = format!(
        "MATCH {label_pat} WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
         RETURN count(n) AS c"
    );
    let edge_count_cypher = format!(
        "MATCH {label_pat}-[r]->(m) \
         WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
           AND coalesce(m._min_rank,0) <= $rank AND coalesce(r._min_rank,0) <= $rank \
         RETURN count(r) AS c"
    );
    let node_count: i64 = match state.neo
        .execute(neo_query(&node_count_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", PUBLIC_RANK)).await
    {
        Ok(mut s) => match s.next().await { Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0), _ => 0 },
        Err(e) => return Err(AppError::Internal(e.to_string())),
    };
    let edge_count: i64 = match state.neo
        .execute(neo_query(&edge_count_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", PUBLIC_RANK)).await
    {
        Ok(mut s) => match s.next().await { Ok(Some(row)) => row.get::<i64>("c").unwrap_or(0), _ => 0 },
        Err(e) => return Err(AppError::Internal(e.to_string())),
    };

    let core_cypher = format!(
        "MATCH {label_pat} WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
         OPTIONAL MATCH (n)-[rel]-(nb) \
           WHERE coalesce(rel._min_rank,0) <= $rank AND coalesce(nb._min_rank,0) <= $rank \
         WITH n, count(rel) AS deg \
         ORDER BY deg DESC \
         LIMIT $limit \
         RETURN n"
    );
    let mut core_stream = state.neo
        .execute(neo_query(&core_cypher)
            .param("uid", user_id_str.clone())
            .param("jobIds", job_strs.clone())
            .param("rank", PUBLIC_RANK)
            .param("limit", limit))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let mut nodes: Vec<Value> = Vec::new();
    let mut core_ids: Vec<i64> = Vec::new();
    let mut seen_nodes: std::collections::HashSet<i64> = std::collections::HashSet::new();
    while let Ok(Some(row)) = core_stream.next().await {
        if let Ok(n) = row.get::<Node>("n") {
            if seen_nodes.insert(n.id()) {
                core_ids.push(n.id());
                nodes.push(redact_internal_props(node_to_json(&n)));
            }
        }
    }

    let mut edges: Vec<Value> = Vec::new();
    let mut seen_edges: std::collections::HashSet<i64> = std::collections::HashSet::new();
    if !core_ids.is_empty() {
        let edge_cypher =
            "MATCH (a)-[r]->(b) \
             WHERE id(a) IN $ids AND id(b) IN $ids AND coalesce(r._min_rank,0) <= $rank \
             RETURN r";
        let mut edge_stream = state.neo
            .execute(neo_query(edge_cypher)
                .param("ids", core_ids.clone())
                .param("rank", PUBLIC_RANK))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;
        while let Ok(Some(row)) = edge_stream.next().await {
            if let Ok(r) = row.get::<Relation>("r") {
                if seen_edges.insert(r.id()) {
                    edges.push(redact_internal_props(relation_to_json(&r)));
                }
            }
        }
    }

    let truncated = (nodes.len() as i64) < node_count || (edges.len() as i64) < edge_count;

    // Best-effort audit entry attributed to the compilation's owner (there's
    // no requester identity to log for a public, unauthenticated read).
    // Audit-only claims - never used to authorize anything (the embed read above
    // is already finished and was gated by embed_public + PUBLIC classification),
    // so `code_access: true` here grants nothing.
    let synthetic_claims = JwtClaims {
        sub: owner_id, email: "public-embed".into(), role: "viewer".into(), clearance: None,
        exp: usize::MAX, api_key_rank: None, api_key_id: None, read_only: true, code_access: true,
        agent_override_rank: None,
        on_behalf_rank: None,
    };
    crate::services::audit::log_access(&state.db, &synthetic_claims, "graph.read.public_embed",
        "compilation", &id.to_string(), 0, None, true, None).await;

    Ok(Json(json!({
        "nodes": nodes,
        "edges": edges,
        "nodeCount": node_count,
        "edgeCount": edge_count,
        "truncated": truncated,
    })))
}

#[derive(Deserialize)]
struct SearchQuery {
    q:     String,
    limit: Option<i64>,
}

/// GET /graph/search
/// Full-text search across all nodes belonging to the authenticated user.
async fn graph_search(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Value>> {
    if q.q.is_empty() {
        return Err(AppError::BadRequest("Query parameter 'q' is required".into()));
    }
    let limit = q.limit.unwrap_or(20).min(100);
    let uid   = claims.sub.to_string();
    // Cross-graph search uses the token's base clearance (per-graph grants are
    // scoped to a specific compilation and don't widen a global search).
    let base_rank = get_user_clearance_rank(&state.db, &claims).await;
    // KB-scope: a scoped token may only search within its granted knowledge base(s).
    let scoped = api_key_scoped_jobs(&state.db, &claims).await;
    if matches!(&scoped, Some(j) if j.is_empty()) { return Ok(Json(json!({ "nodes": [] }))); }
    let job_clause = if scoped.is_some() {
        format!("AND {}", crate::services::neo4j::job_scope("n", "jobs"))
    } else {
        String::new()
    };

    let cypher = format!("MATCH (n) \
                  WHERE (n.name CONTAINS $q OR n.label CONTAINS $q) \
                  AND n.user_id = $uid \
                  AND coalesce(n._min_rank,0) <= $rank {job_clause} \
                  RETURN n LIMIT $limit");

    let mut nq = neo_query(&cypher).param("q", q.q.clone()).param("uid", uid.clone()).param("rank", base_rank as i64).param("limit", limit);
    if let Some(jobs) = &scoped { nq = nq.param("jobs", jobs.clone()); }
    let mut stream = state.neo
        .execute(nq)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let mut nodes: Vec<Value> = Vec::new();
    while let Ok(Some(row)) = stream.next().await {
        if let Ok(n) = row.get::<Node>("n") {
            nodes.push(node_to_json(&n));
        }
    }

    // If no results came back, the most likely cause is that `n.user_id` doesn't
    // exist on graph nodes for this deployment (schema mismatch).  Log a debug
    // hint so operators can diagnose without enabling full query tracing.
    if nodes.is_empty() {
        tracing::debug!(
            query = q.q.as_str(),
            user_id = uid.as_str(),
            "graph_search returned 0 results — verify that graph nodes carry a \
             `user_id` property matching the authenticated user's UUID"
        );
    }

    Ok(Json(json!({ "nodes": nodes })))
}

#[derive(Deserialize)]
struct NeighborQuery {
    depth: Option<i64>,
    limit: Option<i64>,
}

/// GET /graph/entity/:name/neighbors
/// Returns a named entity and its direct neighbors (depth 1 or 2).
/// Uses explicit single-hop MATCH patterns so each row yields exactly one
/// (n, r, m) tuple — avoids variable-length path deserialization complexity.
async fn entity_neighbors(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(name): Path<String>,
    Query(q): Query<NeighborQuery>,
) -> Result<Json<Value>> {
    let depth = q.depth.unwrap_or(1).min(2).max(1);
    let limit = q.limit.unwrap_or(50).min(500);
    let uid   = claims.sub.to_string();
    let base_rank = get_user_clearance_rank(&state.db, &claims).await;

    let mut nodes: Vec<Value>        = Vec::new();
    let mut edges: Vec<Value>        = Vec::new();
    let mut seen_nodes: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut seen_rels:  std::collections::HashSet<i64> = std::collections::HashSet::new();

    // Depth-1: anchor → direct neighbour. Both endpoints + the edge must be
    // within the viewer's clearance (legacy elements default to PUBLIC).
    let mut stream = state.neo
        .execute(
            neo_query("MATCH (n {name: $name, user_id: $uid})-[r]-(m) \
                       WHERE (m._owner = $uid OR m.user_id = $uid) \
                         AND coalesce(n._min_rank,0) <= $rank AND coalesce(m._min_rank,0) <= $rank AND coalesce(r._min_rank,0) <= $rank \
                       RETURN n, r, m LIMIT $limit")
                .param("name", name.clone())
                .param("uid", uid.clone())
                .param("rank", base_rank as i64)
                .param("limit", limit),
        )
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    while let Ok(Some(row)) = stream.next().await {
        if let Ok(n) = row.get::<Node>("n") {
            if seen_nodes.insert(n.id()) { nodes.push(node_to_json(&n)); }
        }
        if let Ok(r) = row.get::<Relation>("r") {
            if seen_rels.insert(r.id()) { edges.push(relation_to_json(&r)); }
        }
        if let Ok(m) = row.get::<Node>("m") {
            if seen_nodes.insert(m.id()) { nodes.push(node_to_json(&m)); }
        }
    }

    // Depth-2: extend one more hop from each depth-1 neighbour.
    if depth >= 2 {
        let mut stream2 = state.neo
            .execute(
                neo_query("MATCH (n {name: $name, user_id: $uid})-[]-(mid)-[r2]-(m) \
                           WHERE (mid._owner = $uid OR mid.user_id = $uid) AND (m._owner = $uid OR m.user_id = $uid) \
                             AND coalesce(mid._min_rank,0) <= $rank AND coalesce(m._min_rank,0) <= $rank AND coalesce(r2._min_rank,0) <= $rank \
                           RETURN mid AS n, r2 AS r, m LIMIT $limit")
                    .param("name", name.clone())
                    .param("uid", uid.clone())
                    .param("rank", base_rank as i64)
                    .param("limit", limit),
            )
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;

        while let Ok(Some(row)) = stream2.next().await {
            if let Ok(n) = row.get::<Node>("n") {
                if seen_nodes.insert(n.id()) { nodes.push(node_to_json(&n)); }
            }
            if let Ok(r) = row.get::<Relation>("r") {
                if seen_rels.insert(r.id()) { edges.push(relation_to_json(&r)); }
            }
            if let Ok(m) = row.get::<Node>("m") {
                if seen_nodes.insert(m.id()) { nodes.push(node_to_json(&m)); }
            }
        }
    }

    Ok(Json(json!({ "nodes": nodes, "edges": edges })))
}

#[derive(Deserialize)]
struct EntityDetailQuery {
    #[serde(default = "default_include_chunks")]
    include_chunks: bool,
}
fn default_include_chunks() -> bool { true }

/// GET /compilations/:id/entity/:name
/// Returns full detail for a single entity within a compilation's scope:
/// properties, in/out degree, chunk count, and last source-job metadata.
/// Powers the Obsidian-style Node Detail drawer (Overview + Source tabs).
///
/// `include_chunks` (default true) additionally resolves up to 3 precise
/// grounding chunks (P2a) via the entity's graph `uri` — the "Sources" section.
async fn entity_detail(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path((id, name)): Path<(Uuid, String)>,
    Query(q): Query<EntityDetailQuery>,
) -> Result<Json<Value>> {
    // 1. Verify compilation ownership AND fetch its source_job_ids.
    //    Same scoping rules as `get_graph` — empty source_job_ids means
    //    "default compilation = the user's full graph".
    let row: Option<(Vec<Uuid>,)> = sqlx::query_as(
        "SELECT COALESCE(source_job_ids, '{}'::uuid[])
         FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await?;
    let Some((source_job_ids,)) = row else { return Err(AppError::NotFound); };

    // Clearance check: if a classification level is assigned, verify the user
    // has sufficient clearance_rank to access this compilation's entity data.
    let classification_rank: Option<i32> = sqlx::query_scalar(
        "SELECT cl.rank FROM compilations c
         JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1 AND c.user_id = $2"
    ).bind(id).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();

    let eff_rank = effective_rank_for_compilation(&state.db, &claims, id).await;
    if let Some(rank) = classification_rank {
        if eff_rank < rank {
            crate::services::audit::log_access(&state.db, &claims, "entity.read",
                "entity", &name, eff_rank, None, false, Some("insufficient clearance")).await;
            return Err(AppError::Forbidden("Insufficient clearance".into()));
        }
    }
    crate::services::audit::log_access(&state.db, &claims, "entity.read",
        "entity", &name, eff_rank, None, true, None).await;

    let user_id_str = claims.sub.to_string();
    let job_strs: Vec<String> = source_job_ids.iter().map(|u| u.to_string()).collect();

    // 2. Build scope clause — mirrors get_graph: jobs only, empty means empty.
    let where_clause = crate::services::neo4j::job_scope("n", "jobIds");

    // 3. Run the Cypher. `name` is bound as a parameter — never interpolated, so
    //    spaces / slashes / newlines / unicode in the name are all safe.
    //    Per-element clearance gates the entity itself. When several nodes share
    //    the same name (common after extraction before fusion), pick the
    //    CANONICAL one DETERMINISTICALLY: highest total degree first, then lowest
    //    internal id as a stable tie-break — never an arbitrary `LIMIT 1`.
    let cypher = format!(
        "MATCH (n:Entity {{name: $name}}) WHERE {where_clause} AND coalesce(n._min_rank,0) <= $rank \
         OPTIONAL MATCH (n)-[ro]->() \
         OPTIONAL MATCH ()-[ri]->(n) \
         WITH n, count(DISTINCT ro) AS outDegree, count(DISTINCT ri) AS inDegree \
         ORDER BY (outDegree + inDegree) DESC, id(n) ASC \
         RETURN n, outDegree, inDegree LIMIT 1"
    );

    let mut stream = state.neo
        .execute(
            neo_query(&cypher)
                .param("name", name.clone())
                .param("uid", user_id_str)
                .param("jobIds", job_strs)
                .param("rank", eff_rank as i64),
        )
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let row = stream.next().await.map_err(|e| AppError::Internal(e.to_string()))?;
    let Some(row) = row else { return Err(AppError::NotFound); };

    let n: Node = row.get::<Node>("n").map_err(|_| AppError::NotFound)?;
    let out_degree: i64 = row.get::<i64>("outDegree").unwrap_or(0);
    let in_degree:  i64 = row.get::<i64>("inDegree").unwrap_or(0);

    let node_json = node_to_json(&n);
    let props     = node_props(&n);

    // Extract `_source_job` from node properties for the postgres enrichment
    // step. Neo4j only stores the most-recent extraction — that's by design.
    let source_job_uuid: Option<Uuid> = props.get("_source_job")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok());

    // 4. Postgres enrichment — file name + created_at for the source job.
    let last_source_job: Value = if let Some(sj_id) = source_job_uuid {
        let row: Option<(Uuid, String, Option<String>, Option<String>, chrono::DateTime<chrono::Utc>)> =
            sqlx::query_as(
                "SELECT id, type,
                        input->>'fileName' AS file_name,
                        input->>'text'     AS text_input,
                        created_at
                   FROM jobs
                  WHERE id = $1 AND user_id = $2"
            ).bind(sj_id).bind(claims.sub).fetch_optional(&state.db).await?;
        match row {
            Some((jid, jtype, file_name, text_input, created_at)) => {
                // Fall back to a truncated text preview when no fileName
                // (i.e. raw text extraction, not file upload).
                let source = file_name.unwrap_or_else(|| {
                    text_input
                        .map(|t| {
                            let trimmed: String = t.chars().take(60).collect();
                            if t.chars().count() > 60 { format!("{trimmed}…") } else { trimmed }
                        })
                        .unwrap_or_else(|| "(unknown source)".into())
                });
                json!({ "id": jid, "type": jtype, "source": source, "createdAt": created_at })
            }
            None => Value::Null,
        }
    } else {
        Value::Null
    };

    // 5. Chunk count — text chunks mentioning this entity that the caller may
    //    see (same structured-OR-ILIKE match + clearance filter as /kex/chunks).
    let chunk_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM text_chunks
          WHERE user_id = $1
            AND COALESCE(min_rank, 0) <= $3
            AND (
                 entity_mentions @> jsonb_build_array(jsonb_build_object('name', $2))
              OR content ILIKE '%' || $2 || '%'
            )"
    ).bind(claims.sub).bind(&name).bind(eff_rank).fetch_one(&state.db).await.unwrap_or(0);

    // 6. P2a — grounded nodes: precise grounding chunks via the node's graph uri
    //    (falls back to an empty list when the node predates P2a and has no uri,
    //    or when the caller opts out via ?include_chunks=false).
    let grounding_chunks: Vec<Value> = if q.include_chunks {
        match props.get("uri").and_then(|v| v.as_str()) {
            Some(uri) => fetch_grounding_chunks(&state, &claims, uri).await,
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };

    // 7. Compose the response — reuse fields from node_to_json, add the extras.
    Ok(Json(json!({
        "entity": {
            "id":              node_json.get("id").cloned().unwrap_or(Value::Null),
            "name":            name,
            "label":           node_json.get("label").cloned().unwrap_or(Value::Null),
            "type":            node_json.get("type").cloned().unwrap_or(Value::Null),
            "properties":      node_json.get("properties").cloned().unwrap_or(Value::Null),
            "inDegree":        in_degree,
            "outDegree":       out_degree,
            "chunkCount":      chunk_count,
            "lastSourceJob":   last_source_job,
            "groundingChunks": grounding_chunks,
        }
    })))
}

// ── A2 + A3: Entity dossiers (the HOT memory tier) ────────────────────────────
//
// A dossier is a compiled, authoritative per-entity memory: an LLM-synthesized
// summary, the entity's relations as key_facts (with confidence), the origin
// files it came from, and a timeline. It is the highest-trust block injected at
// the TOP of the RAG/agent prompt (A3) so "who is X / where does X come from" is
// answered directly, never hedged.
//
// `GET /api/kg/dossier?name=X` returns the dossier, building it on-the-fly via
// FUSE when missing (owner + clearance scoped). `POST /api/kg/dossier/pin`
// toggles the `pinned` flag.

#[derive(serde::Serialize, sqlx::FromRow)]
pub(crate) struct Dossier {
    pub id:            Uuid,
    pub entity_uri:    String,
    pub entity_name:   String,
    pub summary:       String,
    pub key_facts:     Value,
    pub origin_files:  Vec<String>,
    pub timeline:      Value,
    pub trust:         f32,
    pub pinned:        bool,
    pub heat:          f32,
    pub access_count:  i32,
}

/// Fetch a stored dossier for (user, entity name), case-insensitive. Returns the
/// highest-heat match when several share a name (different source discriminators).
pub(crate) async fn fetch_dossier_row(
    db: &sqlx::PgPool,
    user_id: Uuid,
    name: &str,
) -> Option<Dossier> {
    sqlx::query_as::<_, Dossier>(
        "SELECT id, entity_uri, entity_name, summary, key_facts, origin_files, \
                timeline, trust, pinned, heat, access_count \
           FROM entity_dossiers \
          WHERE user_id = $1 AND lower(entity_name) = lower($2) \
            AND archived = false \
          ORDER BY pinned DESC, heat DESC, updated_at DESC LIMIT 1"
    ).bind(user_id).bind(name).fetch_optional(db).await.ok().flatten()
}

/// The clearance rank REQUIRED to read an entity's dossier. A dossier synthesises
/// ALL of an entity's facts into authoritative prose, so if ANY contributing fact is
/// above the caller's clearance the WHOLE dossier must be withheld (you can't redact
/// synthesized prose). We derive the ceiling live from the graph — the maximum
/// `_min_rank` across the entity's node and its relations — so it always reflects the
/// current sensitivity. 0 (PUBLIC) when the entity has no facts; on a Neo4j error we
/// fail CLOSED (i32::MAX) so a hiccup never leaks a dossier to a low-clearance caller.
pub(crate) async fn dossier_required_rank(
    state: &Arc<crate::models::AppState>,
    user_id: Uuid,
    name: &str,
) -> i32 {
    let cypher = "MATCH (n) WHERE toLower(n.name) = toLower($name) \
                    AND (n._owner = $uid OR n.user_id = $uid) \
                  OPTIONAL MATCH (n)-[r]-() \
                  RETURN coalesce(max(coalesce(r._min_rank,0)),0) AS relmax, \
                         coalesce(max(coalesce(n._min_rank,0)),0) AS nodemax";
    match state.neo.execute(
        neo4rs::query(cypher).param("name", name).param("uid", user_id.to_string()),
    ).await {
        Ok(mut res) => {
            if let Ok(Some(row)) = res.next().await {
                let relmax = row.get::<i64>("relmax").unwrap_or(0) as i32;
                let nodemax = row.get::<i64>("nodemax").unwrap_or(0) as i32;
                return relmax.max(nodemax);
            }
            0
        }
        Err(_) => i32::MAX, // fail closed
    }
}

/// Dossier read gated for the caller — use on EVERY dossier read path. Denies
/// KB-scoped tokens outright (a dossier is a cross-KB, per-owner aggregate that can't
/// be confined to one granted knowledge base), and withholds any dossier whose
/// aggregated facts exceed the caller's effective clearance. Returns None when the
/// dossier is absent OR withheld — callers must not distinguish the two to a scoped
/// reader (don't reveal existence).
pub(crate) async fn fetch_dossier_row_scoped(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    name: &str,
) -> Option<Dossier> {
    let caller_rank = get_user_clearance_rank(&state.db, claims).await;
    // KB-SCOPED token: serve ONLY the caller's OWN confined dossiers — the ones built
    // scoped-to-grant and stored under `claims.sub` (see build_dossier_via_fuse_scoped).
    // These contain facts exclusively from the granted jobs (leak-safe by construction).
    // The owner's cross-KB aggregate dossiers are NEVER surfaced to a scoped token.
    // Empty grant → nothing. Clearance ceiling is computed over the granted jobs only.
    if let Some(jobs) = api_key_scoped_jobs(&state.db, claims).await {
        if jobs.is_empty() {
            return None;
        }
        let d = fetch_dossier_row(&state.db, claims.sub, name).await?;
        if dossier_required_rank_scoped(state, name, &jobs).await > caller_rank {
            return None;
        }
        return Some(d);
    }
    // UNSCOPED (owner/JWT) — unchanged.
    let d = fetch_dossier_row(&state.db, claims.sub, name).await?;
    if dossier_required_rank(state, claims.sub, name).await > caller_rank {
        return None;
    }
    Some(d)
}

/// Ask FUSE to build/refresh a dossier for one named entity (on-the-fly path).
/// Returns Ok(Some) when built, Ok(None) when the user owns no such entity.
pub(crate) async fn build_dossier_via_fuse(
    state: &Arc<crate::models::AppState>,
    user_id: Uuid,
    name: &str,
) -> Result<Option<()>> {
    let url = format!("{}/dossier/build", state.cfg.fuse_url);
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&dossier_build_body(state, user_id, json!({ "user_id": user_id.to_string(), "entity_name": name })).await)
        .timeout(std::time::Duration::from_secs(180))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("FUSE unreachable: {e}")))?;
    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        let st = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!("FUSE dossier build failed ({st}): {body}")));
    }
    Ok(Some(()))
}

/// Add the DISTILL purpose's generation runtime to a FUSE `/dossier/build` body
/// (spec D8): `distill_model` always, plus `generation_kind/base/model/
/// max_concurrency/api_key` when that runtime is openai_compatible. The key may
/// travel here because this is a direct internal HTTP hop to FUSE, never Redis.
pub(crate) async fn dossier_build_body(
    state: &crate::models::AppState,
    user_id: Uuid,
    mut body: Value,
) -> Value {
    let (distill, gen) =
        crate::services::llm::worker_generation_overrides(&state.db, user_id, "distill", true).await;
    if let Some(map) = body.as_object_mut() {
        map.insert("distill_model".into(), json!(distill.model));
        map.extend(gen);
    }
    body
}

/// KB-SCOPED on-demand dossier build for a colleague token. Asks FUSE to compile the
/// dossier for `name` CONFINED to the caller's granted `source_jobs` (no cross-KB
/// fusion) and store it under `user_id` (the scoped caller — so the colleague's
/// confined dossier never mixes with, nor pollutes, the KB owner's cross-KB aggregate).
/// Leak-safe by construction: FUSE authorizes every node/edge/neighbour on
/// membership in `source_jobs`, so no fact from outside the grant can enter the
/// compiled dossier. Returns Ok(Some) when built, Ok(None) when the grant has no such
/// entity. Passing `entity_name` + `source_job_ids` selects FUSE's scoped build mode.
pub(crate) async fn build_dossier_via_fuse_scoped(
    state: &Arc<crate::models::AppState>,
    user_id: Uuid,
    name: &str,
    source_jobs: &[String],
) -> Result<Option<()>> {
    if source_jobs.is_empty() {
        return Ok(None);
    }
    let url = format!("{}/dossier/build", state.cfg.fuse_url);
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&dossier_build_body(state, user_id, json!({
            "user_id": user_id.to_string(),
            "entity_name": name,
            "source_job_ids": source_jobs,
        })).await)
        .timeout(std::time::Duration::from_secs(180))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("FUSE unreachable: {e}")))?;
    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        let st = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!("FUSE scoped dossier build failed ({st}): {body}")));
    }
    Ok(Some(()))
}

/// Clearance ceiling for a KB-SCOPED dossier read: the max `_min_rank` across the
/// entity's node and its relations, computed ONLY over the caller's granted jobs
/// (membership in `$jobs`) rather than by ownership. Mirrors `dossier_required_rank`
/// but for a colleague token; fails CLOSED (i32::MAX) on a Neo4j error so a hiccup
/// never leaks a confined dossier to a low-clearance caller.
pub(crate) async fn dossier_required_rank_scoped(
    state: &Arc<crate::models::AppState>,
    name: &str,
    jobs: &[String],
) -> i32 {
    if jobs.is_empty() {
        return i32::MAX; // no grant → nothing readable
    }
    let cypher = format!(
        "MATCH (n) WHERE toLower(n.name) = toLower($name) \
                    AND {n_scope} \
                  OPTIONAL MATCH (n)-[r]-(m) WHERE {m_scope} \
                  RETURN coalesce(max(coalesce(r._min_rank,0)),0) AS relmax, \
                         coalesce(max(coalesce(n._min_rank,0)),0) AS nodemax",
        n_scope = crate::services::neo4j::job_scope("n", "jobs"),
        m_scope = crate::services::neo4j::job_scope("m", "jobs"),
    );
    match state.neo.execute(
        neo4rs::query(&cypher).param("name", name).param("jobs", jobs.to_vec()),
    ).await {
        Ok(mut res) => {
            if let Ok(Some(row)) = res.next().await {
                let relmax = row.get::<i64>("relmax").unwrap_or(0) as i32;
                let nodemax = row.get::<i64>("nodemax").unwrap_or(0) as i32;
                return relmax.max(nodemax);
            }
            0
        }
        Err(_) => i32::MAX, // fail closed
    }
}

/// Bump heat / access_count / last_accessed on a dossier that was just injected
/// or read. A3 calls this on every hot-block injection so A4's decay worker has
/// live signal. Best-effort — never fails the request.
pub(crate) async fn bump_dossier_heat(db: &sqlx::PgPool, dossier_id: Uuid) {
    // A4: a fresh access also REVIVES a soft-archived dossier (archived → false),
    // so eviction is reversible the moment a cold entity becomes relevant again.
    // Reinforcement + half-life consolidation live in services/hebb.rs.
    crate::services::hebb::reinforce_dossier(db, dossier_id, crate::services::hebb::Signal::Answer).await;
}

/// A soft-archived (evicted) dossier is still the compiled truth - bring it back
/// instead of paying an LLM rebuild and answering "no dossier" in the meantime.
/// Returns true when a row was revived.
pub(crate) async fn revive_archived_dossier(db: &sqlx::PgPool, user_id: Uuid, name: &str) -> bool {
    sqlx::query(
        "UPDATE entity_dossiers \
            SET archived = false, archived_reason = NULL, heat = GREATEST(heat, 1.0), \
                last_accessed = NOW(), updated_at = NOW() \
          WHERE user_id = $1 AND lower(entity_name) = lower($2) AND archived = true"
    ).bind(user_id).bind(name).execute(db).await
     .map(|r| r.rows_affected() > 0).unwrap_or(false)
}

/// "Users/fabio/Code"-style path for every folder of a user. The agent gateway's
/// `list_graphs` shows where a graph lives so a model picks its knowledge base by
/// placement (personal / project / global), not by guessing from names.
pub(crate) async fn folder_paths(db: &sqlx::PgPool, user_id: Uuid) -> std::collections::HashMap<Uuid, String> {
    let rows: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, name, parent_folder_id FROM kg_folders WHERE user_id = $1"
    ).bind(user_id).fetch_all(db).await.unwrap_or_default();
    let by_id: std::collections::HashMap<Uuid, (String, Option<Uuid>)> =
        rows.into_iter().map(|(i, n, p)| (i, (n, p))).collect();
    let mut out = std::collections::HashMap::new();
    for id in by_id.keys() {
        let mut segs: Vec<String> = Vec::new();
        let mut cur = Some(*id);
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c) { break; } // cyclic tree: stop, never hang
            match by_id.get(&c) {
                Some((n, p)) => { segs.push(n.clone()); cur = *p; }
                None => break,
            }
        }
        segs.reverse();
        out.insert(*id, segs.join("/"));
    }
    out
}

#[derive(Deserialize)]
struct DossierQuery { name: String }

async fn get_dossier(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Query(q): Query<DossierQuery>,
) -> Result<Json<Value>> {
    let name = q.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }

    // 1. Try the stored dossier (SCOPED: KB-scoped tokens get nothing, above-clearance
    //    dossiers are withheld). 2. Build on-the-fly ONLY when truly absent (not merely
    //    withheld — never rebuild just to withhold again, and never build for a scoped
    //    token). 3. Re-read scoped.
    let mut row = fetch_dossier_row_scoped(&state, &claims, &name).await;
    if row.is_none() {
        match api_key_scoped_jobs(&state.db, &claims).await {
            // KB-SCOPED token: build on-demand CONFINED to the granted jobs (leak-safe),
            // stored under this caller; then re-read scoped. `truly_absent` distinguishes
            // "no confined dossier yet" from "exists but withheld above clearance" so we
            // never rebuild just to withhold again. Empty grant builds nothing.
            Some(jobs) if !jobs.is_empty() => {
                let truly_absent = fetch_dossier_row(&state.db, claims.sub, &name).await.is_none();
                if truly_absent {
                    match build_dossier_via_fuse_scoped(&state, claims.sub, &name, &jobs).await? {
                        Some(()) => { row = fetch_dossier_row_scoped(&state, &claims, &name).await; }
                        None => return Err(AppError::NotFound),
                    }
                }
            }
            Some(_) => {} // scoped but granted nothing → NotFound below
            // UNSCOPED (owner/JWT): existing owner-build behaviour.
            None => {
                let truly_absent = fetch_dossier_row(&state.db, claims.sub, &name).await.is_none();
                if truly_absent {
                    match build_dossier_via_fuse(&state, claims.sub, &name).await? {
                        Some(()) => { row = fetch_dossier_row_scoped(&state, &claims, &name).await; }
                        None => return Err(AppError::NotFound),
                    }
                }
            }
        }
    }
    let Some(d) = row else { return Err(AppError::NotFound); };

    // Reading a dossier counts as a hot access (drives A4 heat/decay).
    bump_dossier_heat(&state.db, d.id).await;
    crate::services::audit::log_access(&state.db, &claims, "dossier.read",
        "dossier", &d.entity_name, 0, None, true, None).await;

    // P2a — grounded nodes: the dossier's own `entity_uri` is a dossier-scoped
    // key (name|type|source_job), not the graph uri, so resolve the graph node's
    // uri by name first, then fetch its precise grounding chunks.
    let grounding_chunks: Vec<Value> = match resolve_graph_uri(&state, claims.sub, &d.entity_name).await {
        Some(uri) => fetch_grounding_chunks(&state, &claims, &uri).await,
        None => Vec::new(),
    };

    Ok(Json(json!({
        "id":              d.id,
        "entityUri":       d.entity_uri,
        "entityName":      d.entity_name,
        "summary":         d.summary,
        "keyFacts":        d.key_facts,
        "originFiles":     d.origin_files,
        "timeline":        d.timeline,
        "trust":           d.trust,
        "pinned":          d.pinned,
        "heat":            d.heat,
        "accessCount":     d.access_count + 1,
        "groundingChunks": grounding_chunks,
    })))
}

#[derive(Deserialize)]
struct PinReq {
    name: String,
    #[serde(default)] pinned: Option<bool>,
}

async fn pin_dossier(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<PinReq>,
) -> Result<Json<Value>> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }
    let Some(d) = fetch_dossier_row(&state.db, claims.sub, &name).await else {
        return Err(AppError::NotFound);
    };
    // Explicit value, or toggle the current state.
    let new_pinned = req.pinned.unwrap_or(!d.pinned);
    sqlx::query("UPDATE entity_dossiers SET pinned = $1, updated_at = NOW() WHERE id = $2")
        .bind(new_pinned).bind(d.id).execute(&state.db).await?;
    crate::services::audit::log_access(&state.db, &claims, "dossier.pin",
        "dossier", &d.entity_name, 0, None, true, None).await;
    Ok(Json(json!({ "entityName": d.entity_name, "pinned": new_pinned })))
}

// ── A3: hot-block rendering for prompt injection ──────────────────────────────

/// Render a dossier as a labeled HOT, authoritative prompt block. Used by both the
/// RAG fast path and the agent/deep path so the trust tier is explicit + STRUCTURAL
/// (the block is ordered above retrieved chunks AND labeled with its trust tier),
/// not just prompt wording.
pub(crate) fn render_dossier_block(d: &Dossier) -> String {
    let mut s = String::new();
    let tier = if d.pinned { "PINNED / DOSSIER (authoritative)" } else { "DOSSIER (authoritative)" };
    s.push_str(&format!(
        "=== HOT BLOCK · TRUST TIER 1 · {tier} · trust={:.2} ===\n",
        d.trust
    ));
    s.push_str(&format!("Entity: {}\n", d.entity_name));
    if !d.summary.is_empty() {
        s.push_str(&format!("Summary: {}\n", d.summary));
    }
    if let Some(facts) = d.key_facts.as_array() {
        if !facts.is_empty() {
            s.push_str("Key facts:\n");
            for f in facts.iter().take(15) {
                let rel = f.get("rel").and_then(|v| v.as_str()).unwrap_or("");
                let tgt = f.get("target").and_then(|v| v.as_str()).unwrap_or("");
                let dir = f.get("direction").and_then(|v| v.as_str()).unwrap_or("out");
                let conf = f.get("confidence").and_then(|v| v.as_f64());
                let arrow = if dir == "in" { "←" } else { "→" };
                let rel_h = rel.replace('_', " ").to_lowercase();
                match conf {
                    Some(c) => s.push_str(&format!(
                        "  - {} {rel_h} {arrow} {} (confidence {:.2})\n", d.entity_name, tgt, c)),
                    None => s.push_str(&format!(
                        "  - {} {rel_h} {arrow} {}\n", d.entity_name, tgt)),
                }
            }
        }
    }
    if !d.origin_files.is_empty() {
        s.push_str(&format!("Origin files: {}\n", d.origin_files.join(", ")));
    }
    if let Some(tl) = d.timeline.as_array() {
        if !tl.is_empty() {
            s.push_str("Timeline:\n");
            for t in tl.iter().take(10) {
                let fact = t.get("fact").and_then(|v| v.as_str()).unwrap_or("");
                s.push_str(&format!("  - {fact}\n"));
            }
        }
    }
    s.push_str("=== END HOT BLOCK ===\n");
    s
}

/// Resolve which of the caller's dossiers a free-text query REFERENCES, by
/// case-insensitive word-boundary match of each dossier's entity_name against the
/// query. Returns the matched dossier entity names (longest first, so "Ground
/// Control" wins over "Control"). This is the A3 query→dossier linker; it runs
/// BEFORE retrieval so the hot block can be injected at the top of the prompt.
pub(crate) async fn dossiers_referenced_by_query(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    query: &str,
) -> Vec<String> {
    // KB-scoped tokens get NO dossiers (cross-KB per-owner aggregates) — deny early.
    if api_key_scope(db, claims).await.is_some() {
        return Vec::new();
    }
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT entity_name FROM entity_dossiers \
          WHERE user_id = $1 AND archived = false"
    ).bind(claims.sub).fetch_all(db).await.unwrap_or_default();
    let q_lower = query.to_lowercase();
    let mut matched: Vec<String> = names
        .into_iter()
        .filter(|n| {
            let nl = n.to_lowercase();
            if nl.is_empty() { return false; }
            // Word-boundary-ish containment: the name appears, bounded by non-alnum.
            match q_lower.find(&nl) {
                Some(idx) => {
                    let before_ok = idx == 0
                        || !q_lower.as_bytes()[idx - 1].is_ascii_alphanumeric();
                    let after = idx + nl.len();
                    let after_ok = after >= q_lower.len()
                        || !q_lower.as_bytes()[after].is_ascii_alphanumeric();
                    before_ok && after_ok
                }
                None => false,
            }
        })
        .collect();
    matched.sort_by_key(|n| std::cmp::Reverse(n.len()));
    matched
}

/// A3 entry point for the RAG/agent paths: given the caller and a set of candidate
/// entity names referenced by the query, return the rendered hot block(s) for any
/// that HAVE a dossier (or pinned fact), most-trusted first, and bump their heat.
/// Returns (rendered_block, matched_entity_names). Empty when none match — the
/// caller then falls through to ordinary hybrid retrieval (no regression).
pub(crate) async fn collect_hot_blocks(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    candidate_names: &[String],
    max_blocks: usize,
) -> (String, Vec<String>) {
    // Every dossier is fetched through the SCOPED read: KB-scoped tokens get nothing,
    // and any dossier whose facts exceed the caller's clearance is withheld — so a
    // low-clearance/scoped caller can never have above-grant dossier prose injected
    // into their RAG answer.
    let mut blocks: Vec<(f32, bool, String, Uuid, String)> = Vec::new();
    let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    for name in candidate_names {
        if name.trim().is_empty() { continue; }
        if let Some(d) = fetch_dossier_row_scoped(state, claims, name).await {
            if seen.insert(d.id) {
                let rendered = render_dossier_block(&d);
                blocks.push((d.trust, d.pinned, rendered, d.id, name.clone()));
            }
        }
    }
    // Rank: pinned first, then trust desc.
    blocks.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)));
    blocks.truncate(max_blocks);

    let mut matched: Vec<String> = Vec::new();
    let mut out = String::new();
    for (_, _, rendered, id, name) in &blocks {
        out.push_str(rendered);
        out.push('\n');
        bump_dossier_heat(&state.db, *id).await;
        matched.push(name.clone());
    }
    (out, matched)
}

// ── Graph mutation: correct / edit the knowledge graph ────────────────────────
//
// These endpoints let a user (or the Pi agent on their behalf) FIX the graph
// when it carries a falsehood — e.g. a hallucinated `Fabio -[co_founder_of]->
// Codex` edge. Deleting a relationship/node:
//   1. removes it from Neo4j immediately (scoped to the caller's owned graph), and
//   2. records the correction in `knowledge_corrections` so re-extraction of the
//      same source never re-introduces it ("remember").
// All mutations are owner-or-admin only and audited. Relationship types are
// matched via `type(r) = $rel` (parameter-safe) for deletes; for ADD the type
// must be interpolated, so it is validated with `is_valid_neo4j_label` first.

/// Resolve the Neo4j mutation scope for a compilation the caller may EDIT.
/// Owner, or admin (who may edit any user's graph). Returns the compilation's
/// `source_job_ids` (empty = the owner's full graph) plus the owner's uid — node
/// scoping uses the OWNER's uid because that is what `_owner` carries, and any
/// recorded correction is tied to the owner (re-extraction runs as them).
async fn resolve_mutation_scope(
    db: &sqlx::PgPool,
    claims: &JwtClaims,
    compilation_id: Uuid,
) -> Result<(Vec<Uuid>, Uuid)> {
    // KB-scope gate (covers BOTH the REST handlers and the agent-tool wrappers,
    // since add/delete-relationship and delete-node both route through here): a
    // KB-scoped access token may only mutate compilations in its grant set.
    enforce_kb_write_scope(db, claims, compilation_id).await?;
    // Codebase-access gate (078), same place and for the same reason: every
    // node/relationship mutation - REST handler AND agent tool arm (delete_node,
    // delete_relationship/correct_relationship, add_relationship) - resolves its
    // scope here, so one gate closes all of them before any side effect.
    enforce_code_capability(db, claims, compilation_id).await?;
    let owned: Option<(Vec<Uuid>,)> = sqlx::query_as(
        "SELECT COALESCE(source_job_ids,'{}'::uuid[]) FROM compilations WHERE id=$1 AND user_id=$2"
    ).bind(compilation_id).bind(claims.sub).fetch_optional(db).await?;
    if let Some((jobs,)) = owned {
        return Ok((jobs, claims.sub));
    }
    if claims.role == "admin" {
        let any: Option<(Vec<Uuid>, Uuid)> = sqlx::query_as(
            "SELECT COALESCE(source_job_ids,'{}'::uuid[]), user_id FROM compilations WHERE id=$1"
        ).bind(compilation_id).fetch_optional(db).await?;
        if let Some((jobs, owner)) = any { return Ok((jobs, owner)); }
    }
    Err(AppError::NotFound)
}

#[derive(Deserialize)]
struct RelMutation {
    #[serde(rename = "compilationId")] compilation_id: Uuid,
    head: String,
    #[serde(rename = "relType")] rel_type: String,
    tail: String,
    reason: Option<String>,
}

/// Core: delete a (head)-[rel]->(tail) edge from the owner's graph and remember
/// the correction. Shared by the HTTP handler and the Pi agent tool. Returns the
/// number of edges deleted (0 if it wasn't there — the correction is still kept).
pub(crate) async fn delete_relationship_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    compilation_id: Uuid,
    head: &str,
    rel: &str,
    tail: &str,
    reason: Option<&str>,
) -> Result<i64> {
    let (head, tail, rel) = (head.trim(), tail.trim(), rel.trim());
    if head.is_empty() || tail.is_empty() || rel.is_empty() {
        return Err(AppError::BadRequest("head, relType and tail are required".into()));
    }
    let (jobs, owner) = resolve_mutation_scope(&state.db, claims, compilation_id).await?;
    let owner_str = owner.to_string();
    let job_strs: Vec<String> = jobs.iter().map(|u| u.to_string()).collect();
    // Jobs only — see neo4j::job_scope. The owner-wide fallback let a mutation on an
    // EMPTY knowledge base reach into every other knowledge base of the account.
    let scope = crate::services::neo4j::job_scope("a", "jobIds");

    // Match the edge, collect, FOREACH-delete, return the count (clean even after delete).
    let cypher = format!(
        "MATCH (a {{name: $head}})-[r]->(b {{name: $tail}}) \
         WHERE type(r) = $rel AND {scope} \
         WITH collect(r) AS rels \
         FOREACH (x IN rels | DELETE x) \
         RETURN size(rels) AS deleted"
    );
    let mut stream = state.neo.execute(
        neo_query(&cypher)
            .param("head", head.to_string())
            .param("tail", tail.to_string())
            .param("rel",  rel.to_string())
            .param("uid",  owner_str)
            .param("jobIds", job_strs),
    ).await.map_err(|e| AppError::Internal(e.to_string()))?;
    let deleted: i64 = match stream.next().await.map_err(|e| AppError::Internal(e.to_string()))? {
        Some(row) => row.get::<i64>("deleted").unwrap_or(0),
        None => 0,
    };

    // Remember the correction (always — the caller asserted it is false) so the KEX
    // relation writer skips it on every future extraction.
    sqlx::query(
        "INSERT INTO knowledge_corrections
            (user_id, compilation_id, element_kind, head, rel_type, tail, action, reason)
         VALUES ($1,$2,'edge',$3,$4,$5,'delete',$6)"
    ).bind(owner).bind(compilation_id)
     .bind(head).bind(rel).bind(tail).bind(reason)
     .execute(&state.db).await?;

    let eff = effective_rank_for_compilation(&state.db, claims, compilation_id).await;
    crate::services::audit::log_access(&state.db, claims, "graph.delete_relationship",
        "compilation", &compilation_id.to_string(), eff, None, true, None).await;
    Ok(deleted)
}

/// DELETE /api/kg/relationship  — remove a (head)-[relType]->(tail) edge and
/// remember the correction so it is never re-extracted. Idempotent.
async fn delete_relationship(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<RelMutation>,
) -> Result<Json<Value>> {
    let deleted = delete_relationship_core(
        &state, &claims, req.compilation_id, &req.head, &req.rel_type, &req.tail,
        req.reason.as_deref(),
    ).await?;
    Ok(Json(json!({ "ok": true, "deleted": deleted, "remembered": true })))
}

/// Core: add a (head)-[rel]->(tail) edge between two existing entities. Shared by
/// the HTTP handler and the agent tool. Returns the number of edges created.
pub(crate) async fn add_relationship_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    compilation_id: Uuid,
    head: &str,
    rel: &str,
    tail: &str,
) -> Result<i64> {
    let (head, tail, rel) = (head.trim(), tail.trim(), rel.trim());
    if head.is_empty() || tail.is_empty() || rel.is_empty() {
        return Err(AppError::BadRequest("head, relType and tail are required".into()));
    }
    // Relationship type cannot be parametrised in Cypher — validate to prevent injection.
    if !is_valid_neo4j_label(rel) {
        return Err(AppError::BadRequest(
            "Invalid relType (letters, digits, underscore; must start with a letter)".into()));
    }
    let (jobs, owner) = resolve_mutation_scope(&state.db, claims, compilation_id).await?;
    let owner_str = owner.to_string();
    let job_strs: Vec<String> = jobs.iter().map(|u| u.to_string()).collect();
    // Jobs only, both endpoints — see neo4j::job_scope.
    let scope = format!(
        "{} AND {}",
        crate::services::neo4j::job_scope("a", "jobIds"),
        crate::services::neo4j::job_scope("b", "jobIds"),
    );

    let cypher = format!(
        "MATCH (a {{name: $head}}), (b {{name: $tail}}) WHERE {scope} \
         MERGE (a)-[r:{rel}]->(b) \
         ON CREATE SET r._owner = $uid, r._min_rank = 0, r._manual = true \
         RETURN count(r) AS created"
    );
    let mut stream = state.neo.execute(
        neo_query(&cypher)
            .param("head", head.to_string())
            .param("tail", tail.to_string())
            .param("uid",  owner_str)
            .param("jobIds", job_strs),
    ).await.map_err(|e| AppError::Internal(e.to_string()))?;
    let created: i64 = match stream.next().await.map_err(|e| AppError::Internal(e.to_string()))? {
        Some(row) => row.get::<i64>("created").unwrap_or(0),
        None => 0,
    };
    if created == 0 {
        return Err(AppError::BadRequest(
            "Could not add relationship — head or tail entity not found in this graph".into()));
    }
    let eff = effective_rank_for_compilation(&state.db, claims, compilation_id).await;
    crate::services::audit::log_access(&state.db, claims, "graph.add_relationship",
        "compilation", &compilation_id.to_string(), eff, None, true, None).await;
    Ok(created)
}

/// POST /api/kg/relationship  — manually add a (head)-[relType]->(tail) edge
/// between two existing entities the caller owns.
async fn add_relationship(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<RelMutation>,
) -> Result<Json<Value>> {
    let created = add_relationship_core(
        &state, &claims, req.compilation_id, &req.head, &req.rel_type, &req.tail,
    ).await?;
    Ok(Json(json!({ "ok": true, "created": created })))
}

#[derive(Deserialize)]
struct NodeMutation {
    #[serde(rename = "compilationId")] compilation_id: Uuid,
    name: String,
    reason: Option<String>,
}

/// Core: detach-delete an entity from the owner's graph and remember it. Shared
/// by the HTTP handler and the agent tool. Returns the number of nodes deleted.
pub(crate) async fn delete_node_core(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    compilation_id: Uuid,
    name: &str,
    reason: Option<&str>,
) -> Result<i64> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }
    let (jobs, owner) = resolve_mutation_scope(&state.db, claims, compilation_id).await?;
    let owner_str = owner.to_string();
    let job_strs: Vec<String> = jobs.iter().map(|u| u.to_string()).collect();
    // Jobs only — see neo4j::job_scope.
    let scope = crate::services::neo4j::job_scope("n", "jobIds");

    let cypher = format!(
        "MATCH (n {{name: $name}}) WHERE {scope} \
         WITH collect(n) AS ns \
         FOREACH (x IN ns | DETACH DELETE x) \
         RETURN size(ns) AS deleted"
    );
    let mut stream = state.neo.execute(
        neo_query(&cypher)
            .param("name", name.to_string())
            .param("uid",  owner_str)
            .param("jobIds", job_strs),
    ).await.map_err(|e| AppError::Internal(e.to_string()))?;
    let deleted: i64 = match stream.next().await.map_err(|e| AppError::Internal(e.to_string()))? {
        Some(row) => row.get::<i64>("deleted").unwrap_or(0),
        None => 0,
    };

    sqlx::query(
        "INSERT INTO knowledge_corrections
            (user_id, compilation_id, element_kind, head, action, reason)
         VALUES ($1,$2,'node',$3,'delete',$4)"
    ).bind(owner).bind(compilation_id).bind(name).bind(reason)
     .execute(&state.db).await?;

    let eff = effective_rank_for_compilation(&state.db, claims, compilation_id).await;
    crate::services::audit::log_access(&state.db, claims, "graph.delete_node",
        "compilation", &compilation_id.to_string(), eff, None, true, None).await;
    Ok(deleted)
}

/// DELETE /api/kg/node  — detach-delete an entity (and remember it).
async fn delete_node(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<NodeMutation>,
) -> Result<Json<Value>> {
    let deleted = delete_node_core(
        &state, &claims, req.compilation_id, &req.name, req.reason.as_deref(),
    ).await?;
    Ok(Json(json!({ "ok": true, "deleted": deleted, "remembered": true })))
}

/// GET /api/kg/corrections  — list the caller's recorded corrections (audit/UI).
async fn list_corrections(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
) -> Result<Json<Value>> {
    // KB-scope: a scoped token only sees corrections in its granted knowledge base(s)
    // (rows carry head/rel/tail fact values — must not leak cross-KB).
    let scoped = api_key_scope(&state.db, &claims).await;
    if matches!(&scoped, Some(s) if s.is_empty()) { return Ok(Json(json!({ "corrections": [] }))); }
    let scoped_comps: Option<Vec<Uuid>> = scoped.map(|s| s.into_iter().collect());
    let rows = sqlx::query_as::<_, (
        Uuid, Option<Uuid>, String, String, Option<String>, Option<String>, String, Option<String>,
        chrono::DateTime<chrono::Utc>
    )>(
        "SELECT id, compilation_id, element_kind, head, rel_type, tail, action, reason, created_at
           FROM knowledge_corrections WHERE user_id = $1
             AND ($2::uuid[] IS NULL OR compilation_id = ANY($2))
          ORDER BY created_at DESC LIMIT 200"
    ).bind(claims.sub).bind(&scoped_comps).fetch_all(&state.db).await?;
    let items: Vec<Value> = rows.into_iter().map(
        |(id, comp, kind, head, rel, tail, action, reason, created)| json!({
            "id": id, "compilationId": comp, "elementKind": kind,
            "head": head, "relType": rel, "tail": tail,
            "action": action, "reason": reason, "createdAt": created,
        })
    ).collect();
    Ok(Json(json!({ "corrections": items })))
}

// ── P3: fact-conflict resolution ──────────────────────────────────────────────
//
// A fact conflict (fact_conflicts, detected by KEX write-time / FUSE post-merge
// scan) is two+ sources asserting DIFFERENT values for a FUNCTIONAL relation of
// the same entity. Resolution picks the correct value; the losing edges are
//   1. deleted from Neo4j (source AND merged graphs — name-based, owner-scoped,
//      same shape as delete_relationship_core), and
//   2. recorded in knowledge_corrections (action='delete') so re-extraction of
//      the same sources can never resurrect them ("remember"),
// then the winner edge is stamped `_authority='current'` and the conflict row
// is marked resolved. `dismiss` marks the row dismissed and touches nothing.

/// Mirror of the Python `safe_rel_type` (kg_builder / conflicts.py): the
/// registry stores canonical lowercase relation names (ceo_of); Neo4j edges
/// carry the sanitised uppercase type (CEO_OF).
fn neo4j_rel_type(relation: &str) -> String {
    let upper = relation.to_uppercase();
    let mut safe = String::with_capacity(upper.len());
    let mut prev_us = true; // treat leading separators as trimmed
    for c in upper.chars() {
        if c.is_ascii_alphanumeric() {
            safe.push(c);
            prev_us = false;
        } else if !prev_us {
            safe.push('_');
            prev_us = true;
        }
    }
    let safe = safe.trim_end_matches('_').to_string();
    if safe.is_empty() {
        return "RELATED_TO".into();
    }
    if safe.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return format!("REL_{safe}");
    }
    safe
}

/// Pure: the distinct competing values in a conflict's `tails` JSONB.
pub(crate) fn conflict_tail_values(tails: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = tails.as_array() {
        for t in arr {
            if let Some(v) = t.get("value").and_then(|v| v.as_str()) {
                if !v.is_empty() && !out.iter().any(|x| x == v) {
                    out.push(v.to_string());
                }
            }
        }
    }
    out
}

/// Pure: validate the request and decide the resolution.
/// Ok(None) = dismiss; Ok(Some(winner)) = accept that value, delete the rest.
fn decide_fact_resolution(
    action: &str,
    dismiss: bool,
    picked_tail: Option<&str>,
    authority_winner: Option<&str>,
    tail_values: &[String],
) -> std::result::Result<Option<String>, String> {
    if dismiss || action == "dismiss" {
        return Ok(None);
    }
    match action {
        "accept_winner" => {
            let w = authority_winner.unwrap_or("").trim();
            if w.is_empty() {
                return Err("conflict has no computed authority winner".into());
            }
            if !tail_values.iter().any(|v| v == w) {
                return Err("authority winner is no longer among the competing values".into());
            }
            Ok(Some(w.to_string()))
        }
        "pick" => {
            let p = picked_tail.unwrap_or("").trim();
            if p.is_empty() {
                return Err("pickedTail is required for action 'pick'".into());
            }
            if !tail_values.iter().any(|v| v == p) {
                return Err("pickedTail is not among the competing values".into());
            }
            Ok(Some(p.to_string()))
        }
        other => Err(format!("unknown action: {other}")),
    }
}

/// Pure: (head, tail) of one edge given the conflict's key side.
/// tail-keyed (e.g. ceo_of): the VALUE is the head, the key entity the tail.
/// head-keyed (e.g. located_in): the key entity is the head, the VALUE the tail.
fn conflict_edge_names(key_side: &str, key_name: &str, value: &str) -> (String, String) {
    if key_side == "tail" {
        (value.to_string(), key_name.to_string())
    } else {
        (key_name.to_string(), value.to_string())
    }
}

#[derive(Deserialize)]
struct ResolveFactConflictReq {
    /// "accept_winner" (take the computed authority winner), "pick"
    /// (take `pickedTail`), or "dismiss" (not a real conflict — keep all).
    action: String,
    #[serde(rename = "pickedTail")]
    picked_tail: Option<String>,
    /// Convenience flag: `{ dismiss: true }` behaves like action "dismiss".
    #[serde(default)]
    dismiss: Option<bool>,
    reason: Option<String>,
}

/// POST /api/kg/conflicts/:id/resolve — resolve one fact conflict.
/// Gated owner-or-admin (same policy as the graph mutation endpoints: the
/// owner fixes their own graph; an admin may fix any user's).
async fn resolve_fact_conflict(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<ResolveFactConflictReq>,
) -> Result<Json<Value>> {
    let row = sqlx::query_as::<_, (
        Uuid, Option<Uuid>, String, String, String, Value, Option<String>, String,
    )>(
        "SELECT user_id, compilation_id, relation, key_name, key_side,
                tails, authority_winner, status
         FROM fact_conflicts WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let (owner, comp_id, relation, key_name, key_side, tails, winner_col, _status) = row;

    // The owner, within the same visibility rule the conflict queue applies
    // (clearance cap, grant, Codebase access, KB-scope — see
    // classification::conflict_access). An admin SESSION may still fix another
    // user's graph (same policy as the graph mutation endpoints); an admin's
    // access token may not, as tokens are the limited surface. Anyone else must
    // not even learn the row exists.
    let admin_session = claims.role == "admin" && claims.api_key_id.is_none();
    if !(admin_session && owner != claims.sub) {
        crate::routes::classification::conflict_access(&state.db, &claims, owner, comp_id).await?;
    }

    let tail_values = conflict_tail_values(&tails);
    let decision = decide_fact_resolution(
        &req.action,
        req.dismiss.unwrap_or(false),
        req.picked_tail.as_deref(),
        winner_col.as_deref(),
        &tail_values,
    )
    .map_err(AppError::BadRequest)?;

    // Learning loop (migration 086): remember HOW this kind of conflict was
    // decided — the signature is relation + key side, the choice its reason
    // (dismiss / authority winner / most confident / arbitrary pick).
    let signature = crate::services::conflict_memory::fact_signature(&relation, &key_side);
    let chosen = crate::services::conflict_memory::fact_choice(
        decision.as_deref(), winner_col.as_deref(), &tails,
    );
    let features = json!({
        "relation": relation, "keySide": key_side,
        "tailCount": tail_values.len(),
        "hadAuthorityWinner": winner_col.as_deref().is_some_and(|w| !w.trim().is_empty()),
    });

    let Some(winner) = decision else {
        sqlx::query(
            "UPDATE fact_conflicts SET status = 'dismissed', last_evaluated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .execute(&state.db)
        .await?;
        crate::services::audit::log_access(&state.db, &claims, "kg.dismiss_fact_conflict",
            "fact_conflict", &id.to_string(), 0, None, true, None).await;
        crate::services::conflict_memory::record(
            &state.db, "fact", &signature, &chosen, features, claims.sub, comp_id,
        ).await;
        return Ok(Json(json!({ "ok": true, "status": "dismissed" })));
    };

    let reason = req.reason.clone().unwrap_or_else(|| {
        format!("fact-conflict resolution: '{winner}' accepted as current for {relation}({key_name})")
    });
    let (deleted_edges, first_correction) = apply_fact_resolution(
        &state, id, owner, comp_id, &relation, &key_name, &key_side,
        &tail_values, &winner, &reason, "resolved",
    ).await?;

    crate::services::audit::log_access(&state.db, &claims, "kg.resolve_fact_conflict",
        "fact_conflict", &id.to_string(), 0, None, true, None).await;
    crate::services::conflict_memory::record(
        &state.db, "fact", &signature, &chosen, features, claims.sub, comp_id,
    ).await;

    Ok(Json(json!({
        "ok": true,
        "status": "resolved",
        "winner": winner,
        "deletedEdges": deleted_edges,
        "remembered": first_correction.is_some(),
    })))
}

#[derive(Deserialize)]
struct ResolveMergeReviewReq {
    /// "same" (keep the merge, confirmed), "not_same" (split: the pair never
    /// merges again; the compilation is re-merged), or "dismiss" (no opinion).
    action: String,
    reason: Option<String>,
}

/// Pure: what a merge-review answer does to the row. Err = unknown action.
pub(crate) fn decide_merge_review(action: &str) -> std::result::Result<(&'static str, Option<&'static str>), String> {
    match action.trim() {
        "same" => Ok(("resolved", Some("same"))),
        "not_same" => Ok(("resolved", Some("not_same"))),
        "dismiss" => Ok(("dismissed", None)),
        other => Err(format!("unknown action '{other}' (same | not_same | dismiss)")),
    }
}

/// POST /api/kg/merge-reviews/:id/resolve — answer one doubtful entity merge.
/// The merge already happened; "same" confirms it, "not_same" records a
/// cannot-link and queues a re-merge that splits the node, "dismiss" drops the
/// card. Every answer feeds the decision memory. Same access policy as fact
/// conflicts: the owner within the conflict visibility rule, or an admin session.
async fn resolve_merge_review(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<ResolveMergeReviewReq>,
) -> Result<Json<Value>> {
    let row = sqlx::query_as::<_, (Uuid, Option<Uuid>, Option<String>, Vec<String>, Option<f32>, String)>(
        "SELECT user_id, compilation_id, entity_a_type, methods, score, status
         FROM review_queue WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let (owner, comp_id, entity_type, methods, score, status) = row;

    let admin_session = claims.role == "admin" && claims.api_key_id.is_none();
    if !(admin_session && owner != claims.sub) {
        crate::routes::classification::conflict_access(&state.db, &claims, owner, comp_id).await?;
    }
    if status != "pending" {
        return Err(AppError::BadRequest(format!("merge review is already {status}")));
    }
    let (new_status, decision) = decide_merge_review(&req.action).map_err(AppError::BadRequest)?;

    sqlx::query(
        "UPDATE review_queue
         SET status = $1, decision = $2, decision_reason = $3, decided_by = $4,
             decided_at = NOW(), updated_at = NOW()
         WHERE id = $5 AND status = 'pending'",
    )
    .bind(new_status)
    .bind(decision)
    .bind(req.reason.as_deref())
    .bind(claims.sub)
    .bind(id)
    .execute(&state.db)
    .await?;

    let signature = crate::services::conflict_memory::entity_merge_signature(
        entity_type.as_deref().unwrap_or(""),
        methods.first().map(String::as_str).unwrap_or(""),
        score.unwrap_or(0.0) as f64,
    );
    let chosen = crate::services::conflict_memory::entity_merge_choice(req.action.trim())
        .unwrap_or_else(|| "dismiss".into());
    crate::services::conflict_memory::record(
        &state.db, "entity_merge", &signature, &chosen,
        json!({ "entityType": entity_type, "methods": methods, "score": score }),
        claims.sub, comp_id,
    ).await;
    crate::services::audit::log_access(&state.db, &claims, "kg.resolve_merge_review",
        "merge_review", &id.to_string(), 0, None, true, None).await;

    // A split only takes effect through a re-merge; queue it for the owner so
    // the person clicks once and the graph follows.
    let refresh_job = match (decision, comp_id) {
        (Some("not_same"), Some(cid)) => Some(crate::routes::kex::enqueue_fuse_refresh(&state, owner, claims.api_key_id, cid).await?),
        _ => None,
    };

    // Learning, stage A: enough answers for this type → propose the threshold
    // that separates them best (a proposal, applied only by a click).
    if decision.is_some() {
        if let Some(t) = entity_type.as_deref() {
            maybe_propose_learned_threshold(&state, owner, comp_id, t).await;
        }
    }

    Ok(Json(json!({
        "ok": true,
        "status": new_status,
        "decision": decision,
        "refreshJobId": refresh_job,
    })))
}

// ── Merge rules (migration 097) ───────────────────────────────────────────────

use crate::services::merge_rules::{self as rules, Rule};

/// Reviews with a LIMES score needed before the threshold learner speaks.
const LEARN_MIN_DECISIONS: usize = 10;
/// A learned threshold must move at least this much to be worth a proposal.
const LEARN_MIN_DELTA: f64 = 0.05;
/// The floor the worker applies when no rule exists (short names).
const DEFAULT_NAME_FLOOR: f64 = 0.40;

#[derive(Deserialize)]
struct MergeRulesQuery {
    #[serde(rename = "compilationId")]
    compilation_id: Option<Uuid>,
}

fn rule_json(row: &MergeRuleRow) -> Value {
    let parsed = Rule::parse(&row.rule).ok();
    json!({
        "id": row.id,
        "compilationId": row.compilation_id,
        "entityType": row.entity_type,
        "rule": row.rule,
        "ls": row.ls,
        "sentence": parsed.as_ref().map(|r| r.sentence(&row.entity_type)),
        "origin": row.origin,
        "status": row.status,
        "evidence": row.evidence,
        "sourceText": row.source_text,
        "version": row.version,
        "createdAt": row.created_at,
        "decidedAt": row.decided_at,
    })
}

#[derive(sqlx::FromRow)]
struct MergeRuleRow {
    id: Uuid,
    user_id: Uuid,
    compilation_id: Option<Uuid>,
    entity_type: String,
    rule: Value,
    ls: String,
    origin: String,
    status: String,
    evidence: Value,
    source_text: Option<String>,
    version: i32,
    created_at: chrono::DateTime<chrono::Utc>,
    decided_at: Option<chrono::DateTime<chrono::Utc>>,
}

const RULE_COLS: &str = "id, user_id, compilation_id, entity_type, rule, ls, origin, status, evidence, source_text, version, created_at, decided_at";

async fn load_rule(db: &sqlx::PgPool, id: Uuid) -> Result<MergeRuleRow> {
    sqlx::query_as::<_, MergeRuleRow>(&format!("SELECT {RULE_COLS} FROM merge_rules WHERE id = $1"))
        .bind(id).fetch_optional(db).await?.ok_or(AppError::NotFound)
}

/// The owner's active rule for a type: the compilation's own first, else global.
async fn active_rule(db: &sqlx::PgPool, owner: Uuid, comp: Option<Uuid>, entity_type: &str) -> Option<MergeRuleRow> {
    sqlx::query_as::<_, MergeRuleRow>(&format!(
        "SELECT {RULE_COLS} FROM merge_rules
         WHERE user_id = $1 AND entity_type = $2 AND status = 'active'
           AND (compilation_id = $3 OR compilation_id IS NULL)
         ORDER BY compilation_id NULLS LAST LIMIT 1"))
        .bind(owner).bind(entity_type).bind(comp)
        .fetch_optional(db).await.ok().flatten()
}

/// GET /api/kg/merge-rules?compilationId= — the caller's rules: active and
/// proposed rows, plus the built-in default for every type the trail has seen
/// without a rule of its own, each with its sentence.
async fn list_merge_rules(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Query(q): Query<MergeRulesQuery>,
) -> Result<Json<Value>> {
    if let Some(cid) = q.compilation_id {
        crate::routes::classification::conflict_access(&state.db, &claims, claims.sub, Some(cid)).await?;
    }
    let rows = sqlx::query_as::<_, MergeRuleRow>(&format!(
        "SELECT {RULE_COLS} FROM merge_rules
         WHERE user_id = $1 AND status IN ('active', 'proposed')
           AND ($2::uuid IS NULL OR compilation_id = $2 OR compilation_id IS NULL)
         ORDER BY entity_type, status, created_at DESC"))
        .bind(claims.sub).bind(q.compilation_id)
        .fetch_all(&state.db).await?;
    let mut out: Vec<Value> = rows.iter().map(rule_json).collect();

    // Types seen in the merge trail without an active rule → the default, so
    // the panel can show what applies today.
    let seen: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT entity_type FROM merge_links
         WHERE user_id = $1 AND ($2::uuid IS NULL OR compilation_id = $2) AND entity_type <> ''")
        .bind(claims.sub).bind(q.compilation_id)
        .fetch_all(&state.db).await.unwrap_or_default();
    for t in seen {
        if rows.iter().any(|r| r.entity_type == t && r.status == "active") { continue; }
        let r = Rule::default_name_rule(DEFAULT_NAME_FLOOR);
        out.push(json!({
            "id": Value::Null, "compilationId": Value::Null, "entityType": t,
            "rule": serde_json::to_value(&r).unwrap_or(Value::Null), "ls": r.to_ls(),
            "sentence": format!("{} (built-in default; 55 % for long names)", r.sentence(&t).trim_end_matches('.')),
            "origin": "default", "status": "active", "evidence": {}, "sourceText": Value::Null,
            "version": 0, "createdAt": Value::Null, "decidedAt": Value::Null,
        }));
    }
    Ok(Json(json!({ "rules": out })))
}

#[derive(Deserialize)]
struct CreateMergeRuleReq {
    #[serde(rename = "compilationId")]
    compilation_id: Option<Uuid>,
    #[serde(rename = "entityType")]
    entity_type: String,
    /// A structured rule, or
    rule: Option<Value>,
    /// a person's own words, translated by the configured local model.
    text: Option<String>,
}

/// POST /api/kg/merge-rules — a new PROPOSED rule from a structured rule or
/// from plain words. Returns the proposal with its sentence and an estimate of
/// what it would do to the last merge; nothing is applied until /apply.
async fn create_merge_rule(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<CreateMergeRuleReq>,
) -> Result<Json<Value>> {
    let entity_type = req.entity_type.trim().to_lowercase();
    if entity_type.is_empty() {
        return Err(AppError::BadRequest("entityType is required".into()));
    }
    if let Some(cid) = req.compilation_id {
        crate::routes::classification::conflict_access(&state.db, &claims, claims.sub, Some(cid)).await?;
    }
    let (rule, origin, source_text) = match (&req.rule, req.text.as_deref().map(str::trim).filter(|t| !t.is_empty())) {
        (Some(v), _) => (Rule::parse(v).map_err(AppError::BadRequest)?, "human", req.text.clone()),
        (None, Some(text)) => (translate_rule_text(&state, claims.sub, text).await?, "human", Some(text.to_string())),
        (None, None) => return Err(AppError::BadRequest("send a rule or a text".into())),
    };
    let preview = rule_preview(&state.db, claims.sub, req.compilation_id, &entity_type, &rule).await;
    let row = insert_rule(&state.db, claims.sub, req.compilation_id, &entity_type, &rule, origin,
                          json!({ "preview": preview }), source_text.as_deref()).await?;
    Ok(Json(json!({ "rule": rule_json(&row), "preview": preview })))
}

async fn insert_rule(
    db: &sqlx::PgPool, owner: Uuid, comp: Option<Uuid>, entity_type: &str, rule: &Rule,
    origin: &str, evidence: Value, source_text: Option<&str>,
) -> Result<MergeRuleRow> {
    let version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM merge_rules
         WHERE user_id = $1 AND entity_type = $2 AND compilation_id IS NOT DISTINCT FROM $3")
        .bind(owner).bind(entity_type).bind(comp).fetch_one(db).await?;
    let row = sqlx::query_as::<_, MergeRuleRow>(&format!(
        "INSERT INTO merge_rules (user_id, compilation_id, entity_type, rule, ls, origin, status, evidence, source_text, version)
         VALUES ($1, $2, $3, $4, $5, $6, 'proposed', $7, $8, $9)
         RETURNING {RULE_COLS}"))
        .bind(owner).bind(comp).bind(entity_type)
        .bind(serde_json::to_value(rule).unwrap_or(Value::Null)).bind(rule.to_ls())
        .bind(origin).bind(evidence).bind(source_text).bind(version)
        .fetch_one(db).await?;
    Ok(row)
}

/// Turn a person's words into a rule with the caller's configured chat model.
async fn translate_rule_text(state: &crate::models::AppState, user_id: Uuid, text: &str) -> Result<Rule> {
    let target = crate::services::llm::resolve_purpose(&state.db, user_id, "agent").await;
    let _slot = crate::services::llm::acquire_slot(state, &target).await;
    let client = reqwest::Client::new();
    let answer = crate::services::llm::chat_once(&client, &target, &rules::translation_system_prompt(), text)
        .await
        .map_err(|e| AppError::BadGateway(format!("the model ({}/{}) did not answer: {e}", target.provider, target.model)))?;
    let v = rules::extract_json(&answer)
        .ok_or_else(|| AppError::BadRequest("could not turn that into a rule; try e.g. 'names at least 60 % similar and same type'".into()))?;
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(AppError::BadRequest(format!("could not express that as a rule: {err}")));
    }
    Rule::parse(&v).map_err(|e| AppError::BadRequest(format!("the model proposed an invalid rule: {e}")))
}

/// What a rule would have done to the last merge, judged on the trail's LIMES
/// scores for this type (threshold changes only; a changed measure needs a run).
async fn rule_preview(db: &sqlx::PgPool, owner: Uuid, comp: Option<Uuid>, entity_type: &str, rule: &Rule) -> Value {
    let current = active_rule(db, owner, comp, entity_type).await
        .and_then(|r| Rule::parse(&r.rule).ok())
        .and_then(|r| r.similarity_threshold())
        .unwrap_or(DEFAULT_NAME_FLOOR);
    let Some(new_t) = rule.similarity_threshold() else {
        return json!({ "note": "This rule has no similarity threshold; its effect shows after the next merge." });
    };
    let scores: Vec<f32> = sqlx::query_scalar(
        "SELECT limes_score FROM merge_links
         WHERE user_id = $1 AND entity_type = $2 AND limes_score IS NOT NULL
           AND ($3::uuid IS NULL OR compilation_id = $3)")
        .bind(owner).bind(entity_type).bind(comp)
        .fetch_all(db).await.unwrap_or_default();
    let scores: Vec<f64> = scores.into_iter().map(|s| s as f64).collect();
    let mut preview = rules::preview_from_scores(&scores, current, new_t);
    if new_t > current {
        let examples: Vec<(String, String, f32)> = sqlx::query_as(
            "SELECT source_name, target_name, limes_score FROM merge_links
             WHERE user_id = $1 AND entity_type = $2 AND limes_score >= $3 AND limes_score < $4
               AND ($5::uuid IS NULL OR compilation_id = $5)
             ORDER BY limes_score LIMIT 5")
            .bind(owner).bind(entity_type).bind(current as f32).bind(new_t as f32).bind(comp)
            .fetch_all(db).await.unwrap_or_default();
        preview["examples"] = json!(examples.iter().map(|(a, b, s)| json!({ "a": a, "b": b, "score": s })).collect::<Vec<_>>());
    }
    preview
}

/// POST /api/kg/merge-rules/:id/apply — the one click: the proposal becomes
/// the active rule of its scope and type (the previous one retires) and the
/// compilation(s) it covers are re-merged.
async fn apply_merge_rule(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    let row = load_rule(&state.db, id).await?;
    if row.user_id != claims.sub {
        return Err(AppError::NotFound);
    }
    if row.status == "active" {
        return Ok(Json(json!({ "ok": true, "status": "active", "refreshJobs": [] })));
    }
    if row.status != "proposed" {
        return Err(AppError::BadRequest(format!("rule is {}", row.status)));
    }
    let jobs = activate_rule(&state, claims.sub, &row).await?;
    sqlx::query("UPDATE merge_rules SET decided_by = $1 WHERE id = $2")
        .bind(claims.sub).bind(id).execute(&state.db).await?;
    crate::services::audit::log_access(&state.db, &claims, "kg.apply_merge_rule",
        "merge_rule", &id.to_string(), 0, None, true, None).await;
    Ok(Json(json!({ "ok": true, "status": "active", "refreshJobs": jobs })))
}

/// POST /api/kg/merge-rules/:id/retire — drop a proposal, or take an active
/// rule out of service (the built-in default applies again after a re-merge).
async fn retire_merge_rule(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    let row = load_rule(&state.db, id).await?;
    if row.user_id != claims.sub {
        return Err(AppError::NotFound);
    }
    sqlx::query("UPDATE merge_rules SET status = 'retired', decided_at = NOW(), decided_by = $1 WHERE id = $2")
        .bind(claims.sub).bind(id).execute(&state.db).await?;
    crate::services::audit::log_access(&state.db, &claims, "kg.retire_merge_rule",
        "merge_rule", &id.to_string(), 0, None, true, None).await;
    Ok(Json(json!({ "ok": true, "status": "retired" })))
}

/// Learning, stage A. Once the owner has answered enough reviews of one type
/// (with a LIMES score each), the threshold that separates "same" from "not
/// the same" best becomes a rule, if it differs enough from the rule in force
/// and no learned proposal is already waiting. It applies on its own when it
/// passes the gate (F1 >= 0.8 on those decisions and better than the rule in
/// force), unless a person set the rule in force or GCTRL_LEARN_AUTO_APPLY is
/// off; otherwise it stays a proposal.
pub(crate) async fn maybe_propose_learned_threshold(
    state: &crate::models::AppState, owner: Uuid, comp: Option<Uuid>, entity_type: &str,
) {
    let entity_type = entity_type.trim().to_lowercase();
    let rows: Vec<(f32, String)> = sqlx::query_as(
        "SELECT limes_score, decision FROM review_queue
         WHERE user_id = $1 AND entity_a_type = $2 AND limes_score IS NOT NULL
           AND decision IN ('same', 'not_same')")
        .bind(owner).bind(&entity_type)
        .fetch_all(&state.db).await.unwrap_or_default();
    let samples: Vec<(f64, bool)> = rows.iter().map(|(s, d)| (*s as f64, d == "same")).collect();
    let Some(learned) = rules::learn_threshold(&samples, LEARN_MIN_DECISIONS) else { return };

    let current_row = active_rule(&state.db, owner, comp, &entity_type).await;
    let current_rule = current_row.as_ref().and_then(|r| Rule::parse(&r.rule).ok())
        .unwrap_or_else(|| Rule::default_name_rule(DEFAULT_NAME_FLOOR));
    let current_t = current_rule.similarity_threshold().unwrap_or(DEFAULT_NAME_FLOOR);
    if (learned - current_t).abs() < LEARN_MIN_DELTA {
        return;
    }
    let scope = current_row.as_ref().and_then(|r| r.compilation_id);
    let waiting: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM merge_rules
         WHERE user_id = $1 AND entity_type = $2 AND status = 'proposed' AND origin = 'learned'
           AND compilation_id IS NOT DISTINCT FROM $3")
        .bind(owner).bind(&entity_type).bind(scope)
        .fetch_one(&state.db).await.unwrap_or(0);
    if waiting > 0 {
        return;
    }
    let proposal = current_rule.with_similarity_threshold(learned);
    let preview = rule_preview(&state.db, owner, scope, &entity_type, &proposal).await;
    let learned_f1 = rules::f1_at(&samples, learned);
    let current_f1 = rules::f1_at(&samples, current_t);
    let human_in_force = current_row.as_ref().is_some_and(|r| r.origin == "human");
    let auto = rules::auto_apply_enabled(std::env::var("GCTRL_LEARN_AUTO_APPLY").ok().as_deref())
        && rules::passes_gate(learned_f1, current_f1)
        && !human_in_force;
    let evidence = json!({
        "source": "review_decisions", "decisions": samples.len(),
        "same": samples.iter().filter(|(_, s)| *s).count(),
        "previousThreshold": current_t, "learnedThreshold": learned,
        "learnedF1": learned_f1, "currentF1": current_f1,
        "gate": if auto { "passed" } else if human_in_force { "kept as proposal: a person set the rule in force" } else { "not passed: proposed" },
        "preview": preview,
    });
    let row = match insert_rule(&state.db, owner, scope, &entity_type, &proposal, "learned", evidence, None).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("merge rules: could not store learned rule for {entity_type}: {e:?}");
            return;
        }
    };
    if auto {
        match activate_rule(state, owner, &row).await {
            Ok(jobs) => tracing::info!(
                "merge rules: learned {entity_type} threshold {learned} applied for {owner} (F1 {learned_f1:.2} vs {current_f1:.2}), {} re-merge(s) queued", jobs.len()
            ),
            Err(e) => tracing::warn!("merge rules: learned rule {} not activated: {e:?}", row.id),
        }
    }
}

/// Make a stored rule the active one of its scope and type (the previous one
/// retires) and queue a re-merge of what it covers. Shared by the click and
/// by the learner's auto-apply.
async fn activate_rule(state: &crate::models::AppState, owner: Uuid, row: &MergeRuleRow) -> Result<Vec<Uuid>> {
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "UPDATE merge_rules SET status = 'retired', decided_at = NOW()
         WHERE user_id = $1 AND entity_type = $2 AND status = 'active'
           AND compilation_id IS NOT DISTINCT FROM $3 AND id <> $4")
        .bind(owner).bind(&row.entity_type).bind(row.compilation_id).bind(row.id)
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE merge_rules SET status = 'active', decided_at = NOW() WHERE id = $1")
        .bind(row.id).execute(&mut *tx).await?;
    tx.commit().await?;

    let comps: Vec<Uuid> = match row.compilation_id {
        Some(c) => vec![c],
        None => sqlx::query_scalar(
            "SELECT DISTINCT compilation_id FROM merge_links WHERE user_id = $1 AND entity_type = $2")
            .bind(owner).bind(&row.entity_type).fetch_all(&state.db).await.unwrap_or_default(),
    };
    let mut jobs = Vec::new();
    for c in comps {
        match crate::routes::kex::enqueue_fuse_refresh(state, owner, None, c).await {
            Ok(j) => jobs.push(j),
            Err(e) => tracing::warn!("merge rule {}: re-merge of {c} not queued: {e:?}", row.id),
        }
    }
    Ok(jobs)
}

/// Apply a fact resolution: delete the losing edges (source AND merged graphs),
/// block them in knowledge_corrections, stamp the winner current and close the
/// row with `final_status` ('resolved' by a human, 'auto_resolved' by the
/// decision memory — services/conflict_memory.rs). Returns
/// (deleted edge count, first knowledge_corrections id).
pub(crate) async fn apply_fact_resolution(
    state: &crate::models::AppState,
    conflict_id: Uuid,
    owner: Uuid,
    comp_id: Option<Uuid>,
    relation: &str,
    key_name: &str,
    key_side: &str,
    tail_values: &[String],
    winner: &str,
    reason: &str,
    final_status: &str,
) -> Result<(i64, Option<Uuid>)> {
    let rel_type = neo4j_rel_type(relation);
    let owner_str = owner.to_string();

    // 1+2. Delete each LOSING edge from Neo4j (owner-scoped, matches source AND
    // merged nodes by name) and remember it in knowledge_corrections so
    // re-extraction is blocked. Same delete shape as delete_relationship_core.
    let mut deleted_edges: i64 = 0;
    let mut first_correction: Option<Uuid> = None;
    for value in tail_values.iter().filter(|v| v.as_str() != winner) {
        let (head, tail) = conflict_edge_names(key_side, key_name, value);
        let cypher =
            "MATCH (a {name: $head})-[r]->(b {name: $tail}) \
             WHERE type(r) = $rel AND a._owner = $uid \
             WITH collect(r) AS rels \
             FOREACH (x IN rels | DELETE x) \
             RETURN size(rels) AS deleted";
        if let Ok(mut stream) = state.neo.execute(
            neo_query(cypher)
                .param("head", head.clone())
                .param("tail", tail.clone())
                .param("rel", rel_type.clone())
                .param("uid", owner_str.clone()),
        ).await {
            if let Ok(Some(row)) = stream.next().await {
                deleted_edges += row.get::<i64>("deleted").unwrap_or(0);
            }
        }

        // Store the CANONICAL lowercase relation (like the vocab emits): the
        // KEX corrections loader sanitises rel_type before comparing, so the
        // block matches the CEO_OF edge type on every future extraction.
        let cid: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO knowledge_corrections
                (user_id, compilation_id, element_kind, head, rel_type, tail, action, reason)
             VALUES ($1, $2, 'edge', $3, $4, $5, 'delete', $6)
             RETURNING id",
        )
        .bind(owner)
        .bind(comp_id)
        .bind(&head)
        .bind(relation)
        .bind(&tail)
        .bind(reason)
        .fetch_optional(&state.db)
        .await?;
        if first_correction.is_none() {
            first_correction = cid;
        }
    }

    // 3. Stamp the winner edge current (and clear any stale superseded marker).
    let (whead, wtail) = conflict_edge_names(key_side, key_name, winner);
    let _ = state.neo.run(
        neo_query(
            "MATCH (a {name: $head})-[r]->(b {name: $tail}) \
             WHERE type(r) = $rel AND a._owner = $uid \
             SET r._authority = 'current' REMOVE r._superseded_by_doc",
        )
        .param("head", whead)
        .param("tail", wtail)
        .param("rel", rel_type.clone())
        .param("uid", owner_str),
    ).await;

    // 4. Close the conflict row.
    sqlx::query(
        "UPDATE fact_conflicts
         SET status = $4, authority_winner = $1,
             resolved_correction_id = $2, last_evaluated_at = now()
         WHERE id = $3",
    )
    .bind(winner)
    .bind(first_correction)
    .bind(conflict_id)
    .bind(final_status)
    .execute(&state.db)
    .await?;

    Ok((deleted_edges, first_correction))
}

// ── Data lineage endpoints ────────────────────────────────────────────────────

/// GET /compilations/:id/lineage
/// Returns the provenance chain for a compilation — which jobs contributed to
/// it, and what sources those jobs came from.  Response is a node/edge graph
/// suitable for direct rendering in the LineagePage DAG visualiser.
async fn get_compilation_lineage(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    // Clearance check first: ensure the user can access this compilation
    // (base clearance raised by any per-graph grant on the token).
    let clearance_rank = effective_rank_for_compilation(&state.db, &claims, id).await;

    let comp = sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
        "SELECT c.id, c.name, c.classification_level_id FROM compilations c
         LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1 AND c.user_id = $2
           AND (cl.rank IS NULL OR cl.rank <= $3)"
    ).bind(id).bind(claims.sub).bind(clearance_rank)
    .fetch_optional(&state.db).await?
    .ok_or(AppError::NotFound)?;

    // Jobs that contributed to this compilation (via compilationId in input or result).
    let jobs = sqlx::query_as::<_, (Uuid, String, String, Value, chrono::DateTime<chrono::Utc>)>(
        "SELECT id, type, status, input, created_at FROM jobs
         WHERE user_id = $1 AND (
           (input->>'compilationId' = $2) OR
           (result->>'compilationId' = $2)
         )
         ORDER BY created_at DESC LIMIT 50"
    ).bind(claims.sub).bind(id.to_string())
    .fetch_all(&state.db).await.unwrap_or_default();

    let compilation_node = json!({
        "id":   format!("comp:{}", comp.0),
        "type": "compilation",
        "label": comp.1,
        "data": { "compilationId": comp.0 }
    });

    let job_nodes: Vec<Value> = jobs.iter().map(|(jid, jtype, status, input, created)| {
        let source = input.get("fileName")
            .or_else(|| input.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        json!({
            "id":    format!("job:{}", jid),
            "type":  "job",
            "label": format!("{}: {}", jtype.replace("kex_", ""), source),
            "data":  { "jobId": jid, "jobType": jtype, "status": status, "createdAt": created }
        })
    }).collect();

    let mut nodes = vec![compilation_node];
    nodes.extend(job_nodes);

    let edges: Vec<Value> = jobs.iter().map(|(jid, _, _, _, _)| json!({
        "id":     format!("job:{}-comp:{}", jid, comp.0),
        "source": format!("job:{}", jid),
        "target": format!("comp:{}", comp.0),
        "label":  "contributed_to"
    })).collect();

    Ok(Json(json!({
        "nodes":           nodes,
        "edges":           edges,
        "compilationId":   comp.0,
        "compilationName": comp.1,
    })))
}

// ── KG export endpoint ────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ExportQuery {
    format: Option<String>,
}

/// GET /compilations/:id/export?format=jsonld|rdf-turtle|graphml
/// Exports the compilation's knowledge graph in the requested format.
/// Default format is JSON-LD.
async fn export_compilation(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(id): Path<Uuid>,
    Query(q): Query<ExportQuery>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse;
    use axum::http::header;

    let clearance_rank = effective_rank_for_compilation(&state.db, &claims, id).await;

    // Fetch compilation + clearance check
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT c.name FROM compilations c
         LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id
         WHERE c.id = $1 AND c.user_id = $2 AND (cl.rank IS NULL OR cl.rank <= $3)"
    )
    .bind(id)
    .bind(claims.sub)
    .bind(clearance_rank)
    .fetch_optional(&state.db)
    .await?;

    let (comp_name,) = row.ok_or(AppError::NotFound)?;

    // Fetch graph data from Neo4j — per-element clearance gates the export too.
    //
    // This used to match `{compilation_id: $cid}`, a property that only the
    // `(:Compilation)` container node carries — so every export returned an empty
    // graph. Membership is the same job scoping the graph view uses.
    let job_strs: Vec<String> = sqlx::query_scalar::<_, Uuid>(
        "SELECT unnest(COALESCE(source_job_ids, '{}'::uuid[])) FROM compilations WHERE id = $1"
    ).bind(id).fetch_all(&state.db).await.unwrap_or_default()
     .into_iter().map(|j| j.to_string()).collect();

    let cypher = format!(
        "MATCH (n) WHERE {n_scope} AND coalesce(n._min_rank,0) <= $rank \
         OPTIONAL MATCH (n)-[r]->(m) \
           WHERE {m_scope} AND coalesce(m._min_rank,0) <= $rank AND coalesce(r._min_rank,0) <= $rank \
         RETURN n, r, m LIMIT 5000",
        n_scope = crate::services::neo4j::job_scope("n", "jobIds"),
        m_scope = crate::services::neo4j::job_scope("m", "jobIds"),
    );
    let mut rows = state.neo.execute(
        neo4rs::query(&cypher)
            .param("jobIds", job_strs)
            .param("rank", clearance_rank as i64)
    ).await.map_err(|e| AppError::Internal(e.to_string()))?;

    let mut nodes: Vec<(String, String, String)> = vec![]; // (id, name, type)
    let mut edges: Vec<(String, String, String)> = vec![]; // (from_id, to_id, rel_type)
    let mut seen_nodes: std::collections::HashSet<i64> = std::collections::HashSet::new();

    while let Ok(Some(row)) = rows.next().await {
        if let Ok(n) = row.get::<neo4rs::Node>("n") {
            if seen_nodes.insert(n.id()) {
                let nid = n.id().to_string();
                let name = n.get::<String>("name").unwrap_or_else(|_| nid.clone());
                let ntype = n.labels().first().copied().unwrap_or("Node").to_string();
                nodes.push((nid, name, ntype));
            }
        }
        if let Ok(r) = row.get::<neo4rs::Relation>("r") {
            if let Ok(m) = row.get::<neo4rs::Node>("m") {
                edges.push((
                    r.start_node_id().to_string(),
                    m.id().to_string(),
                    r.typ().to_string(),
                ));
            }
        }
    }

    let format = q.format.as_deref().unwrap_or("jsonld");
    match format {
        "jsonld" => {
            let graph: Vec<serde_json::Value> = nodes.iter().map(|(nid, name, ntype)| {
                serde_json::json!({
                    "@id":   format!("gctrl:{nid}"),
                    "@type": ntype,
                    "name":  name,
                })
            }).collect();
            // EU AI Act Art. 50(2): exported graphs are AI-extracted content,
            // so the export carries machine-readable provenance.
            let body = serde_json::to_string_pretty(&serde_json::json!({
                "@context": { "@vocab": "https://schema.org/" },
                "creator": {
                    "@type": "SoftwareApplication",
                    "name": "GCTRL",
                    "description": "AI-assisted knowledge graph extraction (ai-generated content)",
                },
                "@graph": graph,
            })).unwrap_or_default();
            let disposition = format!("attachment; filename=\"{comp_name}.jsonld\"");
            Ok((
                [
                    (header::CONTENT_TYPE, "application/ld+json".to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                ],
                body,
            ).into_response())
        }
        "rdf-turtle" => {
            let mut ttl = format!(
                "@prefix gctrl: <https://gctrl.tech/kg/> .\n\
                 @prefix schema: <https://schema.org/> .\n\n"
            );
            for (nid, name, ntype) in &nodes {
                ttl.push_str(&format!(
                    "gctrl:{nid} a schema:{ntype} ;\n  schema:name \"{name}\" .\n\n"
                ));
            }
            for (from, to, rel) in &edges {
                ttl.push_str(&format!("gctrl:{from} gctrl:{rel} gctrl:{to} .\n"));
            }
            let disposition = format!("attachment; filename=\"{comp_name}.ttl\"");
            Ok((
                [
                    (header::CONTENT_TYPE, "text/turtle".to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                ],
                ttl,
            ).into_response())
        }
        "graphml" => {
            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <graphml xmlns=\"http://graphml.graphdrawing.org/graphml\">\n\
                 <graph id=\"G\" edgedefault=\"directed\">\n"
            );
            for (nid, name, ntype) in &nodes {
                let safe_name = name
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                xml.push_str(&format!(
                    "<node id=\"{nid}\"><data key=\"name\">{safe_name}</data>\
                     <data key=\"type\">{ntype}</data></node>\n"
                ));
            }
            for (i, (from, to, rel)) in edges.iter().enumerate() {
                xml.push_str(&format!(
                    "<edge id=\"e{i}\" source=\"{from}\" target=\"{to}\">\
                     <data key=\"type\">{rel}</data></edge>\n"
                ));
            }
            xml.push_str("</graph>\n</graphml>");
            let disposition = format!("attachment; filename=\"{comp_name}.graphml\"");
            Ok((
                [
                    (header::CONTENT_TYPE, "application/xml".to_string()),
                    (header::CONTENT_DISPOSITION, disposition),
                ],
                xml,
            ).into_response())
        }
        _ => Err(AppError::BadRequest("format must be jsonld, rdf-turtle, or graphml".into())),
    }
}

/// GET /graph/entity/:name/lineage
/// Light provenance view — finds which compilations in Neo4j contain this
/// entity name and returns a simple node/edge graph.
async fn entity_lineage(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(name): Path<String>,
) -> Result<Json<Value>> {
    let clearance_rank = get_user_clearance_rank(&state.db, &claims).await;
    let uid = claims.sub.to_string();

    // Filter to compilations owned by this user AND within clearance.
    // Prevents cross-tenant entity enumeration.
    let cypher = "MATCH (e {name: $name})-[:PART_OF]->(c) \
                  WHERE c.user_id = $uid \
                  OPTIONAL MATCH (c)-[:HAS_LEVEL]->(cl) \
                  WITH e, c WHERE cl IS NULL OR cl.rank <= $rank \
                  RETURN e.name AS entity_name, collect(c.compilation_id) AS comp_ids LIMIT 1";

    let comp_ids: Vec<String> = match state.neo
        .execute(
            neo_query(cypher)
                .param("name", name.as_str())
                .param("uid", uid.as_str())
                .param("rank", clearance_rank as i64),
        )
        .await
    {
        Ok(mut rows) => match rows.next().await {
            Ok(Some(row)) => row.get::<Vec<String>>("comp_ids").unwrap_or_default(),
            _ => vec![],
        },
        Err(_) => vec![],
    };

    // Entity node (root of the lineage).
    let entity_node = json!({
        "id":    format!("entity:{name}"),
        "type":  "entity",
        "label": name,
    });

    // One compilation node per containing graph.
    let comp_nodes: Vec<Value> = comp_ids.iter().map(|cid| json!({
        "id":    format!("comp:{cid}"),
        "type":  "compilation",
        "label": cid,
    })).collect();

    // Edges: entity → compilation.
    let edges: Vec<Value> = comp_ids.iter().map(|cid| json!({
        "id":     format!("entity:{name}-comp:{cid}"),
        "source": format!("entity:{name}"),
        "target": format!("comp:{cid}"),
        "label":  "in_graph",
    })).collect();

    let mut nodes = vec![entity_node];
    nodes.extend(comp_nodes);

    Ok(Json(json!({ "nodes": nodes, "edges": edges })))
}

// ── P2a — grounded nodes: pure shape tests ────────────────────────────────────

#[cfg(test)]
mod grounded_nodes_tests {
    use super::grounding_chunk_to_json;
    use chrono::Utc;
    use uuid::Uuid;

    #[test]
    fn grounding_chunk_json_has_expected_keys() {
        let id = Uuid::new_v4();
        let src_doc = Uuid::new_v4();
        let job = Uuid::new_v4();
        let v = grounding_chunk_to_json(id, "hello world", Some(src_doc), Some(job), Utc::now());
        assert_eq!(v["id"], serde_json::json!(id));
        assert_eq!(v["snippet"], "hello world");
        assert_eq!(v["sourceDocumentId"], serde_json::json!(src_doc));
        assert_eq!(v["jobId"], serde_json::json!(job));
        assert!(v["createdAt"].is_string());
    }

    #[test]
    fn grounding_chunk_json_snippet_truncated_to_300_chars() {
        let long_content = "x".repeat(500);
        let v = grounding_chunk_to_json(Uuid::new_v4(), &long_content, None, None, Utc::now());
        assert_eq!(v["snippet"].as_str().unwrap().chars().count(), 300);
    }

    #[test]
    fn grounding_chunk_json_nulls_when_source_and_job_absent() {
        let v = grounding_chunk_to_json(Uuid::new_v4(), "short", None, None, Utc::now());
        assert!(v["sourceDocumentId"].is_null());
        assert!(v["jobId"].is_null());
    }

    #[test]
    fn grounding_chunk_json_short_content_not_truncated() {
        let v = grounding_chunk_to_json(Uuid::new_v4(), "short text", None, None, Utc::now());
        assert_eq!(v["snippet"], "short text");
    }
}

// ── P3 — fact-conflict resolution: pure logic + migration seed tests ─────────

#[cfg(test)]
mod fact_conflict_tests {
    use super::{conflict_edge_names, conflict_tail_values, decide_fact_resolution, decide_merge_review, neo4j_rel_type};
    use serde_json::json;

    // neo4j_rel_type must mirror the Python safe_rel_type exactly, so that the
    // relation stored in relation_registry / fact_conflicts (lowercase
    // canonical) resolves to the edge type kg_builder actually wrote.
    #[test]
    fn rel_type_matches_python_sanitiser() {
        assert_eq!(neo4j_rel_type("ceo_of"), "CEO_OF");
        assert_eq!(neo4j_rel_type("located_in"), "LOCATED_IN");
        assert_eq!(neo4j_rel_type("reports_to"), "REPORTS_TO");
        assert_eq!(neo4j_rel_type("some-rel type!"), "SOME_REL_TYPE");
        assert_eq!(neo4j_rel_type(""), "RELATED_TO");
        assert_eq!(neo4j_rel_type("9lives"), "REL_9LIVES");
    }

    #[test]
    fn tail_values_dedup_and_skip_empty() {
        let tails = json!([
            { "value": "Petra Lausberg", "authority": "current" },
            { "value": "Karl Mehner",   "authority": "superseded" },
            { "value": "Karl Mehner" },
            { "value": "" },
            { "uri": "no-value-key" },
        ]);
        assert_eq!(conflict_tail_values(&tails), vec!["Petra Lausberg", "Karl Mehner"]);
    }

    #[test]
    fn dismiss_via_action_or_flag() {
        let vals = vec!["A".to_string(), "B".to_string()];
        assert_eq!(decide_fact_resolution("dismiss", false, None, Some("A"), &vals), Ok(None));
        assert_eq!(decide_fact_resolution("accept_winner", true, None, Some("A"), &vals), Ok(None));
    }

    #[test]
    fn accept_winner_takes_computed_winner() {
        let vals = vec!["Petra".to_string(), "Karl".to_string()];
        assert_eq!(
            decide_fact_resolution("accept_winner", false, None, Some("Petra"), &vals),
            Ok(Some("Petra".to_string()))
        );
    }

    #[test]
    fn accept_winner_requires_a_winner_still_in_tails() {
        let vals = vec!["Petra".to_string()];
        assert!(decide_fact_resolution("accept_winner", false, None, None, &vals).is_err());
        assert!(decide_fact_resolution("accept_winner", false, None, Some(""), &vals).is_err());
        assert!(decide_fact_resolution("accept_winner", false, None, Some("Gone"), &vals).is_err());
    }

    #[test]
    fn pick_validates_membership() {
        let vals = vec!["Petra".to_string(), "Karl".to_string()];
        assert_eq!(
            decide_fact_resolution("pick", false, Some("Karl"), Some("Petra"), &vals),
            Ok(Some("Karl".to_string()))
        );
        assert!(decide_fact_resolution("pick", false, Some("Nobody"), Some("Petra"), &vals).is_err());
        assert!(decide_fact_resolution("pick", false, None, Some("Petra"), &vals).is_err());
    }

    #[test]
    fn merge_review_answers_map_to_status_and_decision() {
        assert_eq!(decide_merge_review("same"), Ok(("resolved", Some("same"))));
        assert_eq!(decide_merge_review(" not_same "), Ok(("resolved", Some("not_same"))));
        assert_eq!(decide_merge_review("dismiss"), Ok(("dismissed", None)));
        assert!(decide_merge_review("merge").is_err());
        assert!(decide_merge_review("").is_err());
    }

    #[test]
    fn unknown_action_rejected() {
        let vals = vec!["A".to_string()];
        assert!(decide_fact_resolution("resolve", false, None, Some("A"), &vals).is_err());
    }

    // Edge direction: tail-keyed relations (ceo_of person->org) put the VALUE
    // at the head; head-keyed (located_in org->location) at the tail. Getting
    // this backwards would delete the WRONG edge — pin it.
    #[test]
    fn edge_names_respect_key_side() {
        assert_eq!(
            conflict_edge_names("tail", "Synthetron GmbH", "Karl Mehner"),
            ("Karl Mehner".to_string(), "Synthetron GmbH".to_string())
        );
        assert_eq!(
            conflict_edge_names("head", "Synthetron GmbH", "Berlin"),
            ("Synthetron GmbH".to_string(), "Berlin".to_string())
        );
    }

    // ── migration seeds ──────────────────────────────────────────────────────

    const REGISTRY_SQL: &str = include_str!("../../migrations/061_relation_registry.sql");
    const CONFLICTS_SQL: &str = include_str!("../../migrations/062_fact_conflicts.sql");

    #[test]
    fn registry_migration_seeds_the_conservative_set() {
        for rel in [
            "ceo_of", "heads", "reports_to", "located_in",
            "headquartered_in", "born_in", "spin_off_of", "version_of",
        ] {
            assert!(
                REGISTRY_SQL.contains(&format!("('{rel}'")),
                "relation_registry seed must include {rel}"
            );
        }
        // Deliberately EXCLUDED (multi-valued — would create false conflicts).
        for rel in ["works_at", "founded", "member_of", "has_role", "lived_in"] {
            assert!(
                !REGISTRY_SQL.contains(&format!("('{rel}'")),
                "{rel} must NOT be seeded as functional in round 1"
            );
        }
        assert!(REGISTRY_SQL.contains("key_side   TEXT NOT NULL CHECK (key_side IN ('head', 'tail'))"));
        assert!(REGISTRY_SQL.contains("ON CONFLICT (relation) DO NOTHING"));
    }

    #[test]
    fn registry_seed_key_sides_are_correct() {
        // ceo_of / heads are keyed by the TAIL org (one head-person per org);
        // the rest by the HEAD entity. Wrong key_side = conflicts keyed on the
        // wrong end = false positives, so pin each seeded line.
        for (rel, side) in [
            ("ceo_of", "tail"), ("heads", "tail"),
            ("reports_to", "head"), ("located_in", "head"),
            ("headquartered_in", "head"), ("born_in", "head"),
            ("spin_off_of", "head"), ("version_of", "head"),
        ] {
            let line = REGISTRY_SQL
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("('{rel}'")))
                .unwrap_or_else(|| panic!("seed line for {rel} not found"));
            assert!(
                line.contains(&format!("'{side}'")),
                "{rel} must be keyed by {side}: {line}"
            );
        }
        // located_in / headquartered_in are gated to organizations only.
        for rel in ["located_in", "headquartered_in"] {
            let line = REGISTRY_SQL
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("('{rel}'")))
                .unwrap();
            assert!(line.contains("'organization'"), "{rel} must be org-scoped");
        }
    }

    #[test]
    fn fact_conflicts_migration_has_upsert_key_and_status_check() {
        assert!(CONFLICTS_SQL.contains("UNIQUE (user_id, relation, key_uri)"));
        assert!(CONFLICTS_SQL.contains("CHECK (status IN ('open', 'resolved', 'dismissed'))"));
        assert!(CONFLICTS_SQL.contains("CHECK (key_side IN ('head', 'tail'))"));
        assert!(CONFLICTS_SQL.contains("resolved_correction_id UUID REFERENCES knowledge_corrections(id)"));
    }
}

/// Source-level invariants for the per-token "Codebase access" capability
/// (migration 078/079). These handlers touch a compilation the caller NAMES, so
/// each one must run `enforce_code_capability` before any side effect — and the
/// read paths that return chunk text must drop CODE-origin rows. A DB-backed
/// test would need a live Postgres; reading the call sites is the cheap guard
/// that keeps a future edit from quietly dropping one (same trick as
/// `services/neo4j.rs::no_compilation_read_falls_back_to_the_whole_account`).
#[cfg(test)]
mod code_capability_source_invariants {
    /// The body of `fn <name>` — from its signature to the next top-level `fn`.
    fn body<'a>(src: &'a str, name: &str) -> &'a str {
        let sig = format!("fn {name}(");
        let start = src.find(&sig)
            .unwrap_or_else(|| panic!("function {name} not found — was it renamed?"));
        let rest = &src[start + sig.len()..];
        let end = ["\nasync fn ", "\npub async fn ", "\npub(crate) async fn ",
                   "\nfn ", "\npub fn ", "\npub(crate) fn "]
            .iter()
            .filter_map(|pat| rest.find(pat))
            .min()
            .unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn code_kb_mutations_call_enforce_code_capability() {
        let kg = include_str!("kg.rs");
        for f in [
            "update", "delete_one", "refresh", "distill",   // compilation lifecycle
            "set_schedule", "set_acl", "set_wiki_sources",  // configuration
            "communities_core",                             // writes onto the nodes
            "resolve_mutation_scope",                       // node/relationship edits
        ] {
            assert!(
                body(kg, f).contains("enforce_code_capability("),
                "routes/kg.rs::{f} mutates a named compilation but no longer gates on \
                 the Codebase-access capability"
            );
        }
    }

    /// Node/relationship edits (REST handlers AND agent tool arms) all resolve
    /// their scope through `resolve_mutation_scope`, so the gate there is what
    /// covers `delete_node`, `delete_relationship`/`correct_relationship` and
    /// `add_relationship`. If a core stops going through it, the gate is gone.
    #[test]
    fn graph_mutation_cores_route_through_the_gated_scope_resolver() {
        let kg = include_str!("kg.rs");
        for f in ["delete_node_core", "delete_relationship_core", "add_relationship_core"] {
            assert!(
                body(kg, f).contains("resolve_mutation_scope("),
                "routes/kg.rs::{f} no longer resolves scope via resolve_mutation_scope — \
                 the Codebase-access gate for graph mutations was bypassed"
            );
        }
    }

    /// The ingest/write surfaces outside kg.rs.
    #[test]
    fn kex_write_paths_gate_code_knowledge_bases() {
        let kex = include_str!("kex.rs");
        for f in ["extract", "delete_chunk_core", "supersede_chunk_core", "link_job_to_target_or_default"] {
            let b = body(kex, f);
            assert!(
                b.contains("enforce_code_capability(")
                    || b.contains("compilation_is_code(")
                    || b.contains("claims.code_access")
                    // The chunk cores share one gate (delete + supersede resolve the
                    // chunk's origin the same way); the gate itself reads code_access.
                    || b.contains("ensure_chunk_mutable("),
                "routes/kex.rs::{f} writes/deletes knowledge for a named compilation but \
                 no longer checks the Codebase-access capability"
            );
        }
    }

    /// The reads that hand back raw chunk TEXT: RAG answers and the chunks list.
    /// Both must drop CODE-origin material for a token without the capability —
    /// the code tools being refused is worthless if retrieval re-serves the code.
    #[test]
    fn chunk_reads_drop_code_origin_material() {
        let rag = include_str!("rag.rs");
        assert!(
            body(rag, "query").contains("code_chunk_scope("),
            "routes/rag.rs::query no longer drops CODE-origin chunks — a token without \
             Codebase access would get code back as RAG evidence"
        );
        let kex = include_str!("kex.rs");
        assert!(
            body(kex, "list_chunks").contains("c.type::text = 'CODE'"),
            "routes/kex.rs::list_chunks no longer excludes CODE-origin chunks in SQL"
        );
    }
}

// ── CODE compilations default to Users/<name>/Code — pure segment logic ──────

#[cfg(test)]
mod user_folder_segments_tests {
    use super::user_folder_segments;
    use uuid::Uuid;

    #[test]
    fn normal_email_uses_local_part() {
        let uid = Uuid::new_v4();
        assert_eq!(
            user_folder_segments(Some("fabio@5monti.com"), uid),
            vec!["Users".to_string(), "fabio".to_string()]
        );
    }

    #[test]
    fn none_email_falls_back_to_user_id() {
        let uid = Uuid::new_v4();
        assert_eq!(
            user_folder_segments(None, uid),
            vec!["Users".to_string(), uid.to_string()]
        );
    }

    #[test]
    fn empty_local_part_falls_back_to_user_id() {
        let uid = Uuid::new_v4();
        assert_eq!(
            user_folder_segments(Some("@example.com"), uid),
            vec!["Users".to_string(), uid.to_string()]
        );
    }

    #[test]
    fn whitespace_only_local_part_falls_back_to_user_id() {
        let uid = Uuid::new_v4();
        assert_eq!(
            user_folder_segments(Some("   @example.com"), uid),
            vec!["Users".to_string(), uid.to_string()]
        );
    }

    #[test]
    fn whitespace_around_local_part_is_trimmed() {
        let uid = Uuid::new_v4();
        assert_eq!(
            user_folder_segments(Some("  fabio  @5monti.com"), uid),
            vec!["Users".to_string(), "fabio".to_string()]
        );
    }
}

// ── Chunk job scope (KB boundary of chunk retrieval) ──────────────────────────
#[cfg(test)]
mod chunk_scope_tests {
    use super::{chunk_fetch_limit, clamp_chunk_limit, kex_search_query, retain_allowed_chunks, KEX_MAX_QUERY_CHARS};
    use serde_json::{json, Value};
    use std::collections::HashSet;

    fn allow(jobs: &[&str]) -> HashSet<String> { jobs.iter().map(|j| j.to_string()).collect() }
    fn job_of(c: &Value) -> Option<&str> { c.get("job_id").and_then(|v| v.as_str()) }
    fn texts(chunks: &[Value]) -> Vec<&str> {
        chunks.iter().map(|c| c["text"].as_str().unwrap_or("")).collect()
    }

    /// The 2026-09-17 leak in one assertion: a chunk of a job outside the scope
    /// never reaches the caller, whatever KEX returned.
    #[test]
    fn foreign_job_chunks_are_dropped() {
        let chunks = vec![
            json!({ "text": "mine",    "job_id": "job-a" }),
            json!({ "text": "foreign", "job_id": "job-b" }),
            json!({ "text": "mine-2",  "job_id": "job-a" }),
        ];
        let kept = retain_allowed_chunks(chunks, Some(&allow(&["job-a"])), 5, job_of);
        assert_eq!(texts(&kept), vec!["mine", "mine-2"]);
    }

    /// Fail closed: a chunk that cannot be attributed to a job (missing / null /
    /// non-string `job_id`) is not visible under a scope.
    #[test]
    fn chunk_without_job_id_is_dropped_under_scope() {
        let chunks = vec![
            json!({ "text": "no-key" }),
            json!({ "text": "null-job", "job_id": Value::Null }),
            json!({ "text": "num-job",  "job_id": 7 }),
            json!({ "text": "ok",       "job_id": "job-a" }),
        ];
        let kept = retain_allowed_chunks(chunks, Some(&allow(&["job-a"])), 5, job_of);
        assert_eq!(texts(&kept), vec!["ok"]);
    }

    /// `None` = JWT session / unrestricted token: nothing is filtered and nothing
    /// is truncated — today's behaviour exactly, jobless chunks included.
    #[test]
    fn no_scope_leaves_chunks_untouched() {
        let chunks = vec![
            json!({ "text": "a", "job_id": "job-a" }),
            json!({ "text": "b" }),
            json!({ "text": "c", "job_id": "job-c" }),
        ];
        assert_eq!(retain_allowed_chunks(chunks.clone(), None, 1, job_of), chunks);
    }

    /// An empty scope is "nothing visible", not "no filter".
    #[test]
    fn empty_scope_drops_everything() {
        let chunks = vec![json!({ "text": "a", "job_id": "job-a" }), json!({ "text": "b" })];
        assert!(retain_allowed_chunks(chunks, Some(&HashSet::new()), 5, job_of).is_empty());
    }

    /// The limit applies AFTER filtering — cutting first would let foreign hits at
    /// the top of the over-fetch crowd out the caller's own passages.
    #[test]
    fn truncates_after_filtering_and_keeps_rank_order() {
        let mut chunks: Vec<Value> = (0..6)
            .map(|i| json!({ "text": format!("foreign-{i}"), "job_id": "job-b" })).collect();
        chunks.extend((0..4).map(|i| json!({ "text": format!("mine-{i}"), "job_id": "job-a" })));
        let kept = retain_allowed_chunks(chunks, Some(&allow(&["job-a"])), 3, job_of);
        assert_eq!(texts(&kept), vec!["mine-0", "mine-1", "mine-2"]);
    }

    /// KEX reports the job as Postgres/Qdrant stored it; `Uuid::to_string` (the
    /// allow-list) is lowercase. A differently-cased id is still the same job.
    #[test]
    fn job_id_match_ignores_case() {
        let chunks = vec![json!({ "text": "upper", "job_id": "ABCDEF00-0000-0000-0000-000000000001" })];
        let allowed = allow(&["abcdef00-0000-0000-0000-000000000001"]);
        assert_eq!(retain_allowed_chunks(chunks, Some(&allowed), 5, job_of).len(), 1);
    }

    #[test]
    fn limit_is_clamped_with_a_default_of_five() {
        assert_eq!(clamp_chunk_limit(None), 5);
        assert_eq!(clamp_chunk_limit(Some(12)), 12);
        assert_eq!(clamp_chunk_limit(Some(0)), 1);
        assert_eq!(clamp_chunk_limit(Some(-3)), 1);
        assert_eq!(clamp_chunk_limit(Some(50)), 50);
        assert_eq!(clamp_chunk_limit(Some(51)), 50);
        assert_eq!(clamp_chunk_limit(Some(i64::MAX)), 50);
    }

    /// A query KEX would reject (> 2000 chars -> 400 -> "no chunks") is cut, not
    /// passed on; counted in chars, so multi-byte text is never split mid-character.
    #[test]
    fn long_queries_are_cut_to_what_kex_accepts() {
        assert_eq!(kex_search_query("  Was ist DENA?  "), "Was ist DENA?");
        let long = "ä".repeat(KEX_MAX_QUERY_CHARS + 500);
        let cut = kex_search_query(&long);
        assert_eq!(cut.chars().count(), KEX_MAX_QUERY_CHARS);
        assert!(long.starts_with(&cut));
        let exact = "x".repeat(KEX_MAX_QUERY_CHARS);
        assert_eq!(kex_search_query(&exact), exact);
    }

    /// Unscoped requests ask KEX for exactly what they need; scoped ones over-fetch
    /// x10 up to 60 — but never LESS than the requested limit.
    #[test]
    fn scoped_requests_overfetch_bounded() {
        assert_eq!(chunk_fetch_limit(5, false), 5);
        assert_eq!(chunk_fetch_limit(24, false), 24);
        assert_eq!(chunk_fetch_limit(1, true), 10);
        assert_eq!(chunk_fetch_limit(5, true), 50);
        assert_eq!(chunk_fetch_limit(24, true), 60);
        assert_eq!(chunk_fetch_limit(50, true), 60);
        assert_eq!(chunk_fetch_limit(usize::MAX, true), usize::MAX);
    }

    fn rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("src dir readable").flatten() {
            let p = entry.path();
            if p.is_dir() { rust_sources(&p, out); }
            else if p.extension().is_some_and(|e| e == "rs") { out.push(p); }
        }
    }

    /// Source-level guard, same idea as `neo4j::no_compilation_read_falls_back_to_
    /// the_whole_account`: the leak was never inside a helper, it was a call site
    /// that talked to the KEX `/search` endpoint with owner + clearance only. So
    /// this walks EVERY source file of the crate: whoever posts to the worker's
    /// `/search` must resolve `chunk_job_scope`, forward it as `job_ids`, and run
    /// the answer through `retain_allowed_chunks` — once per call site.
    #[test]
    fn every_kex_search_call_site_is_job_scoped() {
        // Split so this file's own test code never looks like a call site.
        let endpoint = ["/sea", "rch\""].concat();
        let worker = ["kex_worker", "_url"].concat();
        let mut files = Vec::new();
        rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 10, "source walk found too few files — guard is blind");

        let mut call_sites = 0;
        for path in files {
            let src = std::fs::read_to_string(&path).expect("source readable");
            let n = src.lines()
                .filter(|l| l.contains(&endpoint) && l.contains(&worker))
                .count();
            if n == 0 { continue; }
            call_sites += n;
            for needle in ["chunk_job_scope(", "retain_allowed_chunks(", "[\"job_ids\"]"] {
                assert!(
                    src.matches(needle).count() >= n,
                    "{} posts to the KEX /search endpoint {n}x but has fewer `{needle}` — a chunk \
                     retrieval path without the knowledge-base job scope leaks passages across \
                     knowledge bases to KB-scoped tokens (docs/security/2026-09-17-chunk-scope.md)",
                    path.display()
                );
            }
        }
        // agent.rs (`search_chunks`) + rag.rs (`/rag/query`). Zero means the needle
        // rotted (URL built differently) and the guard silently checks nothing.
        assert!(call_sites >= 2, "expected the known /search call sites, found {call_sites}");
    }

    /// `groundingChunks` (get_entity / get_dossier / the REST entity + dossier reads)
    /// is the one chunk read that never touches KEX: it selects from `text_chunks`
    /// by entity uri. A uri is shared across knowledge bases, so it needs the same
    /// job allow-list — and must stop early on an empty scope.
    #[test]
    fn grounding_chunks_are_job_scoped() {
        let kg = include_str!("kg.rs");
        let start = kg.find("pub(crate) async fn fetch_grounding_chunks(").expect("fn renamed?");
        let body = &kg[start..start + kg[start..].find("
}
").expect("fn end")];
        assert!(body.contains("api_key_scoped_jobs("), "grounding chunks lost the job scope");
        assert!(body.contains("job_id = ANY($3)"), "grounding chunk SQL no longer filters by job");
        assert!(body.contains("jobs.is_empty()) { return Vec::new(); }"),
                "an empty scope must see no grounding chunks");
    }
}
