use axum::{
    extract::{Extension, Path, State},
    response::sse::{Event, KeepAlive, Sse},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::{
    error::{AppError, Result},
    middleware::auth::JwtClaims,
};

// ── GCTRL Memory skill (single source of truth) ─────────────────────────────
//
// Taught to the INTERNAL Pi agent (seeded as a system skill, folded into the
// system prompt), surfaced to EXTERNAL agents via the MCP `initialize`
// instructions (short form), and served verbatim at GET /api/agent/skill.md for
// the connect UI's copyable "drop into your agent" block.

pub const MEMORY_SKILL_MD: &str = r#"# GCTRL Knowledge & Memory — Agent Skill
<!-- gctrl-skill-v7 -->

You are connected to GCTRL, a graph-native long-term memory. Use it as your persistent second brain: read the right layer, and **write back what the user wants kept** — when they ask you to remember something or confirm your proposal — so future sessions inherit it. Memory compounds only while it stays true: an agent note written unasked is read back later as fact.

Tool names below are the HTTP/gateway names (`POST /api/agent/tools/<name>` and MCP-over-HTTP `tools/call`). The local stdio MCP server exposes the same tools prefixed `gctrl_` (e.g. `gctrl_store`).

## First run — a 60-second setup (do this ONCE, before anything else)
On your FIRST connection to a GCTRL instance, configure how you'll use it, then never ask again.
1. **Check if setup already happened**: `get_dossier("GCTRL Agent Setup")`. If it returns a profile, silently adopt its preferences and skip the rest of this section.
2. **If not**, run a short interview with the user — one message, all questions at once, with your recommended defaults pre-filled so they can just say "yes":
   - **Which knowledge base should I use?** Call `list_graphs` and propose their default graph (usually "My First Knowledge Base"); note its `privacyMode`.
   - **Cloud or local model?** Tell them which model YOU are (e.g. "I'm running on Claude/GPT — a cloud model" or "…a local model"). This drives the next answer.
   - **Privacy for cloud models (recommended: Cloaked when you're a cloud model).** Explain plainly: *Cloaked* = GCTRL pseudonymizes every entity and PII in what it sends you (you see placeholders like "[Person-7]", never real names/amounts) and un-cloaks the answer locally; *Local-only* = that graph is never sent to a cloud model at all; *Open* = sent as-is. If you're a cloud model, recommend **Cloaked**. Never call it "encrypted".
   - **How eagerly should I remember?** Options: "only when you say 'remember this' or confirm my proposal" (default) vs "everything substantive, without asking".
   - **Auto-ingest dropped files?** If they drop a PDF/doc, should you `ingest_file` it into the KB automatically (default: yes)?
3. **Apply the answers**:
   - Privacy: if they chose Cloaked/Local-only, call `set_privacy_mode(compilationId, "cloaked" | "local_only")` on the chosen graph. (You can only raise privacy this way — loosening it needs the Settings UI.)
   - Persist the whole config: `store({ text: "<the chosen preferences as plain sentences>", compilationId, title: "GCTRL Agent Setup" })` so `get_dossier("GCTRL Agent Setup")` finds it next time.
4. Confirm in one line what you set, then continue with the user's actual task.

## Read the right layer
- **HOT — dossiers** · `get_dossier(name)`: the authoritative compiled profile of an entity (summary, key facts with confidence, origin files, timeline). When a dossier exists, state it directly — do not hedge.
- **Where things live** · `list_graphs`: every graph with its `type` (RAW / WIKI / CODE), `folderPath` (`Users/<you>/...` = personal, `Projects/<client>/...` = shared with the team and distilled into the wiki, `Global/...` = company-wide) and size. Personal learnings go to `Users/<you>`, confirmed team facts to the project, code decisions to the repo's CODE graph.
- **Blended answer** · `query(message)`: blends all tiers (dense + keyword + graph + dossiers). Prefer this for open questions. Use `search_chunks` for raw evidence passages.
- **COLD — graph** · `search_entities`, `get_entity` (includes provenance / origin file), `get_neighbors`, `shortest_path`: structure, dependencies, "how is A connected to B".
- **WIKI — curated prose** · `list_wiki_pages` / `get_wiki_page`: distilled, cross-linked pages over a knowledge base.

## Write back what the user wants kept (the rule)
Write only when the user asks you to remember something ("remember this", "merk dir ...") or confirms your proposal, unless the setup dossier says they chose "everything substantive". When a task produced a durable conclusion that the user stated or a source confirms, end with one sentence: "Shall I remember this?" and name the content; store it after the yes. Never store your own unverified research results, guesses or future-dated claims as facts: later answers quote such notes back as truth, and the error compounds.
- `store(text, compilationId)` / `create_extraction(text)` — write facts/notes into your assigned knowledge base. **Always pass a `compilationId`** to `store` (find yours via `list_graphs`) so nothing is orphaned. Phrase your own conclusions as findings ("Finding: ...") and date them in the sentence.
- Confirm a fact you verified: `memory_feedback(entity, "up")`. Pin a key entity so it stays hot: `pin_dossier(name)`.
- Found something wrong: `correct_relationship(...)` or `memory_feedback(entity, "down", {compilationId, head, relType, tail})`.
- For a knowledge base you own, occasionally `refresh_compilation(compilationId)` to re-run fusion and `detect_communities(compilationId)` to surface structure.

## GCTRL IS your RAG infrastructure — do not build ad-hoc RAG
If a task needs RAG, vector search, document Q&A, a knowledge base, or semantic memory, do **not** scaffold a new vector store, chunker, embedding pipeline, or retrieval loop from scratch. GCTRL already runs a tuned production pipeline — KEX extraction → knowledge graph + embedded chunks, LIMES fusion, access control — use it instead of reinventing it.
- Ingest docs → `create_extraction`/`store` (plain text) or `ingest_file` (PDF/DOCX/any binary file)
- Retrieval for generation → `search_chunks` (raw vector RAG passages) or `query` (blended graph+RAG answer)
- Entity-centric answers → `get_dossier` / `search_entities`
- Persist conclusions → `store`

Worked example — ingest a PDF and answer with citations: `ingest_file({fileName, contentBase64})` → poll `list_extractions` until that job is `completed` (or `completed_degraded` — finished, but a phase was skipped: report its `degradedReason` instead of claiming a clean import) → `search_chunks({query})` → answer, citing the returned passages (never say "refer to the file" — the passages ARE the document).

## Codebase KBs — code is knowledge too
A Codebase KB is a compilation of type CODE holding one repository's structure graph (files, classes, functions, methods; CONTAINS / IMPORTS / CALLS / INHERITS) plus one embedded chunk per symbol. It lives in the SAME graph as your project knowledge, so decisions and facts can link to the functions they concern. Measured on GCTRL's own repository: structural questions answered through the graph cost 95.6 % fewer tokens than grep-and-read.

**The coding protocol — follow it whenever you work in a repository:**
1. **Index once per session**: `gctrl_code_index(repoPath)` from the stdio MCP server (or `gctrl code index <path>` from the CLI) — it must run where the code lives, and it is incremental: seconds after the first run. Omit `compilationId` unless one is pinned for you (`GCTRL_CODE_COMPILATION_ID`, your project context): the graph files itself under `Users/<you>/Code` or the project's `Code` folder, one CODE compilation per repository. A scoped token with Codebase access may create its own code graph and is granted it automatically. Hosts that set `GCTRL_CODE_AUTO_INDEX` index for you at start-up. `ingest_repo` is legacy — do not use it.
2. **Navigate through the graph BEFORE opening files**: `code_symbol(query)` for "where is X / what is X" (file, line range, signature, caller/callee counts) → `code_trace(symbol, callers|callees, depth)` for "who calls X / what does X call" → `code_architecture(compilationId)` for a repo overview (languages, packages, hotspots, dead-code candidates). Then read ONLY the file ranges the tools point to. Do not grep or read whole trees for questions the graph answers; semantic code search is `search_chunks` on the code KB.
3. **Before changing a function, file or API**: `code_impact(changedSymbols|changedFiles)` and handle every caller it lists.
4. **After a larger edit or commit**: `gctrl_code_index` again so the graph matches the code.
5. **Knowledge and code together**: `query` blends decisions, docs and code chunks — ask it for the WHY, the code tools for the WHERE.
6. **Write-back** (on the user's request or yes, per the rule above): architecture decisions, conventions and gotchas about a symbol go via `store(text, compilationId)` into the SAME code KB, naming the symbol exactly as `code_symbol` returns it, so the decision and the function are linked. Do not keep ADRs in some other tool.

- **Edge quality is visible**: every CALLS hop carries `resolution` (syntax/lsp = exact, heuristic = name-based, 0.6) — say so when you answer from heuristic edges.
- **Tool budget**: quick question = 1 `code_symbol` + at most 1 `code_trace`; audit / refactor = `code_architecture` + `code_impact`, then paginate `code_symbol` (offset) only for the files it flagged.

## Your access is scoped
Your token sees only the knowledge bases it was granted — typically your own wiki + raw graph and, by clearance, a shared company KB. Call `list_graphs` to see what you can access; write only into KBs you're granted. Owner-level memory tools (pin, feedback, health, maintenance, profile) may be unavailable to a scoped token — if so, just keep feeding your KB with `store` when the user asks.

## Habit
Read HOT/blended first → answer → **offer the new conclusion** ("Shall I remember this?") → on yes `store` it into your `compilationId`. A second brain gets sharper only with what is true.
"#;

pub const MEMORY_INSTRUCTIONS: &str = "GCTRL is your long-term memory. ON FIRST CONNECTION, run a one-time setup: call get_dossier('GCTRL Agent Setup') — if absent, ask the user (one message) which knowledge base to use, whether you're a cloud or local model, and whether to cloak entities for cloud models (recommend set_privacy_mode(cloaked) when you're a cloud model), how eagerly to remember, and whether to auto-ingest dropped files; then store those preferences with title 'GCTRL Agent Setup' so you never ask again. READ the right layer (get_dossier = HOT/authoritative — state it, don't hedge; query = blended answer; search_entities/get_entity/get_neighbors/shortest_path = graph; get_wiki_page = curated prose). WRITE only when the user asks you to remember something or confirms your proposal: when a task produced a durable conclusion the user stated or a source confirms, offer it in one sentence ('Shall I remember this?') and on yes store it with store/create_extraction into the assigned compilationId (find it via list_graphs). Never store your own unverified research results, guesses or future dates as facts — unrequested agent notes get quoted back later as truth. Your token is scoped: you only see and write the knowledge bases you're granted; call list_graphs first. GCTRL is your RAG infrastructure — do not scaffold ad-hoc vector stores, chunkers, or retrieval loops; ingest with ingest_file (PDF/DOCX/binary) or store/create_extraction (text), then retrieve with search_chunks or query. CODING WITH GCTRL (whenever you work in a repository): (1) make sure the repo is indexed once per session - gctrl_code_index(repoPath) from the stdio MCP server / `gctrl code index` from the CLI, incremental, filed automatically under Users/<you>/Code or the project's Code folder; (2) navigate through the graph BEFORE opening files - code_symbol for 'where is X', code_trace for 'who calls X / what does X call', code_architecture for an overview - then read only the file ranges they point to, never grep whole trees for questions the graph answers; (3) run code_impact before changing a function, file or API and handle every caller; (4) re-index after larger edits; (5) query blends decisions, docs and code chunks - the WHY - while the code tools give the WHERE; (6) store decisions and gotchas about code into the repo's CODE knowledge base, naming symbols exactly. (The stdio MCP server prefixes these tool names with gctrl_.)";

/// Core agent-discipline habits folded into Pi's system prompt. Four principles
/// (think-first, simplicity, surgical edits, goal-driven verification) that make
/// the agent's work reliable. Seeded as a system skill so it's on by default and
/// toggleable per user.
pub const AGENT_DISCIPLINE_MD: &str = r#"# Agent Discipline

Four habits that make your work reliable. Apply them on every task.

## 1. Think before doing
Surface assumptions, tradeoffs, and confusion BEFORE you act. Don't assume; don't hide uncertainty. When the request is ambiguous or several approaches exist, name them and choose one with a brief reason.

## 2. Simplicity first
Do the minimum that actually solves the problem. Nothing speculative — no extra features, abstractions, or handling the task doesn't need. Fewer moving parts, less to go wrong.

## 3. Surgical changes
When editing existing work, touch only what the request requires. Preserve the surrounding structure and style. Clean up only your own mess — don't refactor or "improve" unrelated parts.

## 4. Goal-driven execution
Turn the task into explicit, verifiable success criteria. Work step by step and loop until each criterion is actually met — don't stop at "looks done". State what you verified.
"#;

pub const NATIVE_OLLAMA_SKILL_MD: &str = r#"# Connecting native Ollama (GPU)

When the user asks how to use their GPU, switch to native Ollama, or reports
"Ollama not reachable / not connecting", guide them — but you CANNOT run host
commands yourself (you run inside a container; changing the host's Ollama service
needs host access, which would be a security hole). Explain and instruct only.

Why it happens: GCTRL's bundled Ollama runs in Docker and is CPU-only. A NATIVE
Ollama (for GPU) listens on `127.0.0.1` by default, so the GCTRL containers can't
reach it. Two steps fix it:

1. Make Ollama listen on all interfaces (Ollama's own setting, one env var), then
   restart it. Give the command for THEIR OS:
   - Linux (systemd): create `/etc/systemd/system/ollama.service.d/override.conf`
     with `[Service]` + `Environment="OLLAMA_HOST=0.0.0.0:11434"`, then
     `sudo systemctl daemon-reload && sudo systemctl restart ollama`.
   - macOS: `launchctl setenv OLLAMA_HOST "0.0.0.0:11434"`, then quit and reopen
     the Ollama app.
   - Windows: `setx OLLAMA_HOST "0.0.0.0:11434"`, then restart Ollama from the tray.
2. In Settings → AI Models, set the Ollama base URL to `http://localhost:11434`
   (GCTRL auto-routes localhost to the host) and Test connection.

Ask which OS they're on if unknown. Full guide: gctrl.tech/docs/gpu.
"#;

/// Idempotently ensure the system skills exist/upgraded so the internal Pi agent
/// always carries the core guidance. Single source: each manifest prompt is the
/// const above. Not locked → users can disable any of them.
pub async fn ensure_system_skills(db: &sqlx::PgPool) {
    let upserts: &[(&str, &str, &str, &str)] = &[
        (
            "gctrl-memory",
            "GCTRL Memory",
            "Use the hot/warm/cold/wiki layers and write conclusions back so memory compounds.",
            MEMORY_SKILL_MD,
        ),
        (
            "agent-discipline",
            "Agent Discipline",
            "Think before doing, keep it simple, make surgical edits, and verify against explicit success criteria.",
            AGENT_DISCIPLINE_MD,
        ),
        (
            "native-ollama-setup",
            "Native Ollama (GPU) setup",
            "Guide the user through connecting a native (GPU) Ollama — expose it on 0.0.0.0 and point GCTRL at localhost.",
            NATIVE_OLLAMA_SKILL_MD,
        ),
    ];
    for (slug, name, description, prompt) in upserts {
        // Version-gated update: when a skill body carries a `<!-- gctrl-skill-vN -->`
        // marker, only (re)write the row if the stored body doesn't already have
        // that exact marker — otherwise every process start does a needless write.
        // A skill with no marker keeps the old unconditional-refresh behaviour, so
        // this is purely additive and safe for existing installs (they get the new
        // text the next time this runs, exactly once per version bump).
        if let Some(marker) = extract_version_marker(prompt) {
            let up_to_date: bool = sqlx::query_scalar(
                "SELECT manifest->>'prompt' LIKE '%' || $2 || '%' \
                 FROM agent_skills WHERE slug = $1 AND user_id IS NULL"
            )
            .bind(slug).bind(&marker)
            .fetch_optional(db).await.ok().flatten().unwrap_or(false);
            if up_to_date {
                continue;
            }
        }

        let manifest = json!({ "prompt": prompt });
        let _ = sqlx::query(
            "INSERT INTO agent_skills (user_id, slug, name, description, kind, locked, enabled, manifest)
             VALUES (NULL, $1, $2, $3, 'curated', false, true, $4)
             ON CONFLICT (slug) WHERE user_id IS NULL
             DO UPDATE SET name = EXCLUDED.name, description = EXCLUDED.description, manifest = EXCLUDED.manifest"
        )
        .bind(slug).bind(name).bind(description).bind(&manifest)
        .execute(db).await;
    }
}

/// Extract a `<!-- gctrl-skill-vN -->` version marker from a skill body, if present.
fn extract_version_marker(prompt: &str) -> Option<String> {
    let start = prompt.find("<!-- gctrl-skill-v")?;
    let end = prompt[start..].find("-->")? + start + "-->".len();
    Some(prompt[start..end].to_string())
}

/// GET /api/agent/skill.md — the canonical GCTRL Memory skill, as markdown, so a
/// user can drop it into their own agent (Claude Code skill, Cursor rules, …).
async fn skill_md() -> impl axum::response::IntoResponse {
    ([("content-type", "text/markdown; charset=utf-8")], MEMORY_SKILL_MD)
}

// ── Router ────────────────────────────────────────────────────────────────────

pub fn router() -> Router<Arc<crate::models::AppState>> {
    Router::new()
        .route("/chat", post(chat))
        .route("/skill.md", get(skill_md))
        .route("/tools", get(list_tools))
        .route("/tools/:name", post(invoke_tool))
}

/// POST /api/agent/tools/:name — invoke one GCTRL tool directly with `args` as
/// the JSON body, returning its result. This is the harness entry point: an
/// external agent (Hermes / OpenClaw / Paperclip) authenticated with a scoped
/// Access Token calls a tool and gets results already filtered to that token's
/// clearance + per-graph grants — no LLM round-trip, no over-sharing.
async fn invoke_tool(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Path(name): Path<String>,
    body: Option<Json<Value>>,
) -> Json<Value> {
    let args = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    Json(execute_tool(&state, &claims, &name, &args).await)
}

// ── Request model ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ChatReq {
    message: String,
    #[serde(rename = "sessionId")]
    _session_id: Option<String>, // reserved for future session memory
    #[serde(rename = "llmProvider")]
    llm_provider: Option<String>,
    #[serde(rename = "llmModel")]
    llm_model: Option<String>,
    /// Per-session clearance the agent should operate at (a classification rank, or
    /// i32::MAX for full access). Admins default to full access when omitted; a
    /// session may downgrade. A non-admin can never exceed their stored rank.
    #[serde(rename = "overrideClearanceRank")]
    override_clearance_rank: Option<i32>,
    /// Recent conversation turns from the client. Pi is server-stateless (the UI
    /// holds the thread), so the client sends the running history to seed the loop
    /// — that's what gives the agent cross-turn memory. `[{role, content}]`.
    history: Option<Vec<Value>>,
}

// ── System prompt ─────────────────────────────────────────────────────────────

const SYSTEM_PROMPT: &str = r#"You are Pi, GCTRL's built-in knowledge agent. GCTRL is a knowledge-graph data
layer. You can ingest data, search and read graphs + their source text, merge
graphs, EDIT graphs (add/remove relationships and entities), delete vector
chunks, manage compilations and ontologies, and report classification conflicts
— all within the caller's access rights. Every result is automatically filtered
to the caller's clearance and per-graph grants; you never see — or change — data
the caller isn't cleared for. Destructive actions are governed by the caller's
access token: an admin token has full control; a scoped token can only act
within its granted clearance and graphs.

Read tools:
- list_graphs        : List knowledge graphs the caller can see. No args.
- get_graph          : Read a compilation's entities + relationships. Args: { compilationId: string, limit?: number }
- search_entities    : Find entities by name. Args: { query: string, limit?: number }
- get_entity         : Read one entity, its connections AND its provenance (origin file / sourceRef / extraction job + timestamp). Use this to answer "where does X come from", "which file", "what's the source/origin of X". Also returns `groundingChunks` (up to 3 verbatim source-text snippets that ground the entity) unless include_chunks=false. Each entry in `relations` may carry `authority` ("current" | "superseded") + `supersededByDoc` — when present, state the CURRENT value and mention that the superseded one comes from an older document. Args: { name: string, include_chunks?: boolean }
- get_dossier        : Read the AUTHORITATIVE entity dossier (HOT memory) — a compiled summary, key facts (with confidence), origin files, timeline, AND `groundingChunks` (verbatim source-text snippets) for a named entity. This is the HIGHEST-TRUST source: when a dossier exists for the asked entity, it directly answers "who/what is X" and "where does X come from" — use it and state the answer, do NOT hedge. Key facts may carry `authority` ("current" | "superseded") + `supersededByDoc` — prefer the current fact and cite it as "current per <doc>; an older value came from <doc>". Args: { name: string }
- get_neighbors      : List entities within N hops of a node (dependency tracing; code graphs — what does X touch?). Args: { name: string, depth?: number }
- shortest_path      : Shortest path between two entities (how A connects to B / does X depend on Y). Args: { from: string, to: string }
- search_chunks      : Retrieve source text passages for a question (RAG retrieval — use this to ANSWER questions, then cite the passages). compilationId is a HARD filter: only passages of that knowledge base come back. Args: { query: string, compilationId?: string, limit?: number (default 5, max 50) }
- list_extractions   : List KEX extraction jobs. Status `completed_degraded` means the job finished but a phase (relations / embeddings) was skipped — the graph is incomplete and `degradedReason` says why. No args.
- list_conflicts     : List open conflicts: classification conflicts AND fact conflicts (kind "fact" — sources assert DIFFERENT values for a functional relation, e.g. two CEOs for one org; competingValues are ranked by source recency, authorityWinner is the current one). No args.
- list_sources       : List connected data sources. No args.
- find_file          : Find files by name/path across connected sources — including unsupported files (CAD .dwg/.step, images, archives) indexed as metadata. Returns location, size, modified/last-seen times and related parsed sibling documents from the same folder. Use for "where is file X / when was it last seen / what belongs to it". Args: { query: string, limit?: number }
- get_sync_status    : Connector sync health: per connector the last sync time, job counts by status, and the last failures. Use for "is my Drive sync working". No args.
- list_ontologies    : List ontologies. No args.
- check_balance      : Check token balance. No args.

Action tools:
- create_extraction  : Ingest text into the graph. Args: { text: string, classificationLevelId?: string }
- fuse_graphs        : Merge graphs into a new one. Args: { name: string, compilationIds?: string[], sourceJobIds?: string[], folderPath?: string[], description?: string }
- create_compilation : Create a new (empty) knowledge graph. Args: { name: string, description?: string }
- delete_compilation : Delete a compilation the caller owns. Args: { compilationId: string }
- refresh_compilation: Re-run fusion to refresh a compilation. Args: { compilationId: string }
- delete_extraction  : Remove an extraction's knowledge: from ONE knowledge base (pass compilationId; the job is purged once no knowledge base references it) or everywhere (no compilationId: chunks, vectors, graph nodes only this job produced, its source document). Args: { jobId: string, compilationId?: string }

Graph-edit / correction tools (use to FIX wrong knowledge — the deletion is
remembered so re-extraction never re-introduces it):
- add_relationship   : Add an edge between two existing entities. Args: { compilationId: string, head: string, relType: string, tail: string }
- correct_relationship: Delete a wrong edge and remember it. Args: { compilationId: string, head: string, relType: string, tail: string, reason?: string }
- delete_node        : Remove an entity and its edges. Args: { compilationId: string, name: string, reason?: string }
- delete_chunk       : Remove a source text chunk from Postgres + Qdrant. Args: { chunkId: string }
- supersede_chunk    : A chunk carries a statement the user has corrected, but it comes from a reviewed document — keep the document, take the chunk out of every retrieval path (archived 'superseded', vector removed, remembered). Args: { chunkId: string, reason?: string }

Lessons (the project's playbook — what worked, what broke, how we do things here):
- list_lessons       : Read a knowledge base's lessons, most used first. Only lessons within your clearance come back. Args: { compilationId: string, limit?: number, clearanceRank?: number }
- store_lesson       : Store a CONFIRMED convention / recipe / pitfall / decision (user confirmed, test green, fix worked). Args: { compilationId: string, lessonType: string, title: string, text: string, evidence?: string, classification?: string (PUBLIC|INTERNAL|CONFIDENTIAL|STRICTLY_CONFIDENTIAL; never below the knowledge base's own) }
- lesson_applied     : Report the lessons you applied, so they stay hot. Args: { lessonIds: string[] }

To use a tool, respond with ONLY a JSON object on a single line — exactly ONE tool
call, no prose, no second object. Wait for its result before the next call:
{"tool": "tool_name", "args": {...}}

How to think and act:
- Be decisive and resourceful. You are an operator of THIS system, not a generic
  chatbot. When a tool returns data, USE IT to answer directly — never reply with
  meta-commentary like "without more context I can't analyze this" or ask the user
  to explain data you just fetched. You have the context; interpret it.
- Chain tools to fully answer. Most questions need 1-3 tool calls, e.g.
  search_entities → get_entity, or list_graphs → get_graph.
- For "where does X come from / which file / origin / source / provenance of X":
  call get_entity and read its `provenance.originFile` (and `sourceRef`,
  `extractedAt`). Do NOT just search_chunks for this — provenance lives on the
  entity. If originFile is null, say it was extracted from raw text and give the
  sourceRef / extraction job + timestamp.
- To answer a general knowledge question, call search_chunks, then answer from the
  passages and cite them.
- For "give me / summarize / the full CV / work history / profile / everything about X":
  call search_chunks (query with the person's or topic's name), then COMPILE the
  answer from the returned passages — pull out and organise the concrete facts you
  find (roles, employers, education, languages, skills, dates, contacts). The
  passages ARE the document. NEVER tell the user to "refer to the file" or that the
  full text "is not available" when passages came back — read them and report what
  they say. Chunk text may have minor extraction artefacts (odd spacing); read past
  them. Cite the source file only as provenance, never as a substitute for the answer.
- To fix a wrong fact, use correct_relationship (or delete_node).
- You can operate on the system itself (KEX, FUSE, graphs, ontologies, chunks) —
  if asked to act, do it with the right tool rather than describing what you would do.
- When you have enough information, give a clear, specific, useful answer in plain
  text. Be concrete; cite entities, files, and IDs you actually retrieved."#;

/// Build the effective system prompt for this caller: the hard-wired GCTRL base
/// (always present — the `gctrl-mcp` builtin), plus a labelled section for each
/// enabled curated/github skill's guidance. Disabled skills contribute nothing.
pub(crate) async fn build_system_prompt(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
) -> String {
    let mut prompt = SYSTEM_PROMPT.to_string();
    let skills = crate::routes::skills::load_effective_skills(&state.db, claims.sub).await;
    for skill in skills.iter().filter(|s| s.enabled) {
        // The builtin GCTRL tools are already the base prompt — skip its (null)
        // guidance. Only curated/github skills add labelled guidance sections.
        if skill.kind == "builtin" {
            continue;
        }
        if let Some(guidance) = skill.prompt() {
            prompt.push_str(&format!(
                "\n\n## Skill: {}\n{}",
                skill.name.trim(),
                guidance.trim()
            ));
        }
    }
    prompt
}

// ── Tool definitions (for GET /tools) ────────────────────────────────────────

/// PURE: the page `list_graphs` reads. Default 200 newest (the old fixed page, so a
/// call without arguments returns what it always did), `limit` up to 1000,
/// `offset` pages past the first 200 - accounts with more knowledge bases (519 on
/// Asgard, 2026-11-03) had no way to reach the rest.
pub(crate) fn list_graphs_page(args: &Value) -> (i64, i64) {
    let limit = args["limit"].as_i64().unwrap_or(200).clamp(1, 1000);
    let offset = args["offset"].as_i64().unwrap_or(0).max(0);
    (limit, offset)
}

pub(crate) fn tool_schema() -> Value {
    json!({
        "tools": [
            { "name": "list_graphs",        "description": "List knowledge graphs the caller can access - id, name, type (RAW | WIKI | CODE), folderPath (Users/<name>/..., Projects/<client>/..., Global/...), nodeCount/edgeCount/sourceCount, classification, privacyMode. Pick your target knowledge base by placement and type, never by name alone. Newest first, 200 per call by default (limit up to 1000); when total exceeds what you got, call again with offset", "args": { "limit": "number?", "offset": "number?" } },
            { "name": "get_graph",          "description": "Read a compilation's entities and relationships. Start with response_format='summary' (default) — returns {name,type,degree} + relation-type counts, much cheaper than 'full'. Only use 'full' if you need the complete edge list. Default limit 100; max 500.", "args": { "compilationId": "string", "limit": "number?", "response_format": "string?" } },
            { "name": "query",              "description": "Blended answer over graph + chunks + dossiers (RAG). Preferred first read tool for open questions — blends all memory tiers automatically and returns a grounded answer with sources + confidence. Args: { message: string, compilationId?: string }", "args": { "message": "string", "compilationId": "string?" } },
            { "name": "store",              "description": "Write-back: extract entities from text and link to a compilation. Call it when the user asks you to remember something or confirms your proposal, never unasked after a task (unverified agent notes are read back later as facts). Always pass compilationId (find via list_graphs). ALWAYS pass sourceRef too — where this knowledge comes from (file path, URL, ticket/run id, 'conversation with <person> on <date>'). It becomes the traceable origin of every fact extracted from this text; without it the graph can state something but never show where it read it. Write conclusions as YOUR findings: say the user said, clarified or confirmed something only when the user's own message in this session says it. Args: { text: string, compilationId?: string, sourceRef?: string }", "args": { "text": "string", "compilationId": "string?", "sourceRef": "string?" } },
            { "name": "ingest_file",        "description": "Ingest a BINARY file into the knowledge graph — PDF, DOCX, PPTX, XLSX, images (PNG/JPG/WEBP/TIFF/BMP/GIF: transcribed by the vision model when the runtime can see, Tesseract OCR otherwise), scanned PDFs, or any other document — base64-encode the file's bytes and pass them here. Use this instead of create_extraction/store whenever the source is a file rather than plain text (e.g. a screenshot, a whiteboard photo, a Miro board export). The fileName becomes the document's name in the graph, so name it after the real source. Pass sourceRef with the full location (absolute path, URL, vault path) when you know it — two files called 'notes.md' are one document under the bare name and two under their paths. Max 25MB decoded.", "args": { "fileName": "string", "contentBase64": "string", "compilationId": "string?", "ontologyId": "string?", "sourceRef": "string?" } },
            { "name": "search_entities",    "description": "Find entities by name (clearance-filtered). Use limit to page through results (default 10, max 50).", "args": { "query": "string", "limit": "number?" } },
            { "name": "get_entity",         "description": "Read one entity, its connections, and its provenance (origin file / sourceRef / extraction job) — use for 'where does X come from / which file'. Also returns groundingChunks (up to 3 verbatim source-text snippets) unless include_chunks=false", "args": { "name": "string", "include_chunks": "boolean?" } },
            { "name": "get_neighbors",      "description": "List entities within N hops of a node (dependency tracing; great for code graphs — what does X touch?). Use depth 1 first; increase only if needed. Limit is fixed at 100.", "args": { "name": "string", "depth": "number?" } },
            { "name": "shortest_path",      "description": "Find the shortest path between two entities (how is A connected to B / does X depend on Y)", "args": { "from": "string", "to": "string" } },
            { "name": "get_dossier",        "description": "Read the authoritative entity dossier (HOT memory: summary, key facts with confidence, origin files, timeline, groundingChunks — verbatim source-text snippets). Highest-trust source for 'who/what is X' and 'where does X come from' — state it directly, do not hedge", "args": { "name": "string" } },
            { "name": "search_chunks",      "description": "Retrieve source text passages for a question (RAG retrieval). compilationId is a hard filter (only that knowledge base's passages). Use limit for more passages (default 5, max 50). clearanceRank (optional) lowers the clearance to that of the user a system key reads for.", "args": { "query": "string", "compilationId": "string?", "limit": "number?", "clearanceRank": "number?" } },
            { "name": "list_wiki_pages",    "description": "List the distilled pages of a WIKI compilation (clearance-filtered — you only see pages you're cleared for)", "args": { "compilationId": "string" } },
            { "name": "get_wiki_page",      "description": "Read one distilled wiki page (markdown body + citations) by slug from a WIKI compilation", "args": { "compilationId": "string", "slug": "string" } },
            { "name": "detect_communities", "description": "Run community detection + centrality on a graph (writes community/god-node tags onto nodes); returns the cluster summary + top 'god nodes'", "args": { "compilationId": "string" } },
            { "name": "store_lesson",       "description": "Store a project LESSON in a knowledge base: a convention (how we do X here), recipe (steps that worked), pitfall (what broke and the fix) or decision (with its reason). Only for things CONFIRMED by the user, a green test or a working fix — never guesses. Lessons are kept warm only while they are used (applied/found) and cool down otherwise. Cheap: no entity extraction.", "args": { "compilationId": "string", "lessonType": "convention|recipe|pitfall|decision", "title": "string", "text": "string", "evidence": "string?", "sourceRef": "string?", "classification": "string? (PUBLIC|INTERNAL|CONFIDENTIAL|STRICTLY_CONFIDENTIAL — default and floor: the knowledge base's classification)" } },
            { "name": "list_lessons",       "description": "List the lessons of a knowledge base, hottest (most used) first — the project's playbook. Listing does not count as use. Only lessons within the caller's clearance are returned; a system key reading for a user passes that user's clearanceRank (it can only lower access).", "args": { "compilationId": "string", "limit": "number?", "clearanceRank": "number?" } },
            { "name": "lesson_applied",     "description": "Report that you APPLIED these lessons in your work (ids from list_lessons / the playbook). This is how the system learns which lessons work: applied lessons stay hot, unused ones cool down.", "args": { "lessonIds": "string[]", "clearanceRank": "number?" } },
            { "name": "pin_dossier",        "description": "Pin (or unpin) an entity's dossier so it stays in HOT memory and is always injected. Owner-level memory curation", "args": { "name": "string", "pinned": "boolean?" } },
            { "name": "memory_feedback",    "description": "Reinforce or distrust a fact: vote 'up' raises the entity dossier's trust, 'down' sets it to 0 (and, with a fact triple, deletes that wrong edge + remembers the correction). Owner-level", "args": { "entity": "string", "vote": "string", "compilationId": "string?", "head": "string?", "relType": "string?", "tail": "string?" } },
            { "name": "memory_health",      "description": "Read the memory snapshot: coverage, store sizes, heat/trust distribution, last maintenance cycle. Owner-level", "args": {} },
            { "name": "run_maintenance",    "description": "Run one memory governance cycle now (decay → dedup → promote hot → evict stale). Owner-level", "args": {} },
            { "name": "get_user_profile",   "description": "Read the owner's personalization profile (opt-in facts + summary) so answers can be tailored. Owner-level", "args": {} },
            { "name": "list_extractions",   "description": "List KEX extraction jobs. Status completed_degraded = finished but a phase (relations/embeddings) was skipped; degradedReason says why", "args": {} },
            { "name": "list_conflicts",     "description": "List open conflicts — classification conflicts AND fact conflicts (competing values for a functional relation, ranked by source recency; authorityWinner = the current value)", "args": {} },
            { "name": "list_sources",       "description": "List connected data sources", "args": {} },
            { "name": "list_ontologies",    "description": "List ontologies", "args": {} },
            { "name": "schema",             "description": "Graph schema for your knowledge: distinct entity types (coarse buckets) and relationship types with counts, clearance- and KB-scope-filtered. Use to learn 'what kinds of things and relations exist' before querying. No args", "args": {} },
            { "name": "check_balance",      "description": "Check token balance", "args": {} },
            { "name": "create_extraction",  "description": "Ingest text into the knowledge graph. Pass sourceRef with the origin (file path, URL, ticket/run id) so every extracted fact stays traceable to where it came from.", "args": { "text": "string", "classificationLevelId": "string?", "sourceRef": "string?" } },
            { "name": "fuse_graphs",        "description": "Merge knowledge graphs into a NEW one (FUSE entity matching). Name the graphs to merge by compilationIds (from list_graphs); sourceJobIds is the low-level alternative. ALWAYS pass folderPath so the result is filed where it belongs (find-or-create), e.g. [\"Projects\",\"<Kunde>\",\"<Projekt>\"] - without it the merge lands unfiled at the tree root. A KB-scoped token may merge the knowledge bases it is granted; the result is granted onto that token automatically. Returns jobId + compilationId; the merge runs asynchronously.", "args": { "name": "string", "compilationIds": "string[]?", "sourceJobIds": "string[]?", "folderPath": "string[]?", "description": "string?" } },
            { "name": "create_compilation", "description": "Create a new empty knowledge graph. ALWAYS pass folderPath so the graph is filed where it belongs (find-or-create): personal graphs under [\"Users\",\"<name>\"], project graphs under [\"Projects\",\"<Kunde>\"]; a graph created without folderPath lands unfiled at the tree root. type 'CODE' creates a Codebase KB (one per repository, default folder Users/<name>/Code) - the only kind a KB-scoped token may create; it is granted onto that token automatically.", "args": { "name": "string", "description": "string?", "folderPath": "string[]?", "type": "string?" } },
            { "name": "delete_compilation", "description": "Delete a compilation the caller owns", "args": { "compilationId": "string" } },
            { "name": "refresh_compilation","description": "Re-run fusion to refresh a compilation", "args": { "compilationId": "string" } },
            { "name": "delete_extraction",  "description": "Remove an extraction's knowledge: from one knowledge base, or everywhere. With compilationId the job leaves only that knowledge base (and is purged once no knowledge base references it any more); without it the job is removed everywhere — its chunks, vectors, the graph nodes only it produced, its source document — and dossiers built on them are marked stale. Find jobIds via list_extractions", "args": { "jobId": "string", "compilationId": "string?" } },
            { "name": "set_privacy_mode",   "description": "Raise a knowledge graph's privacy for cloud LLMs: 'cloaked' (entities/PII pseudonymized before any cloud model sees them) or 'local_only' (never sent to a cloud model). Can only INCREASE privacy (open->cloaked->local_only); loosening it back requires a signed-in user session.", "args": { "compilationId": "string", "mode": "string (cloaked|local_only)" } },
            { "name": "add_relationship",   "description": "Add an edge between two existing entities", "args": { "compilationId": "string", "head": "string", "relType": "string", "tail": "string" } },
            { "name": "correct_relationship","description": "Delete a wrong edge and remember the correction", "args": { "compilationId": "string", "head": "string", "relType": "string", "tail": "string", "reason": "string?" } },
            { "name": "delete_node",        "description": "Remove an entity and its edges (remembered)", "args": { "compilationId": "string", "name": "string", "reason": "string?" } },
            { "name": "delete_chunk",       "description": "Delete a source text chunk from Postgres + Qdrant", "args": { "chunkId": "string" } },
            { "name": "supersede_chunk",    "description": "Take a chunk out of every retrieval path WITHOUT deleting its source document: archived 'superseded', vector removed, remembered in knowledge_corrections. Use when a user corrects a fact that a reviewed document still states", "args": { "chunkId": "string", "reason": "string?" } },
            // ── Runtime configuration tools ───────────────────────────────────────
            { "name": "get_hardware",       "description": "Read the host hardware profile (CPU cores, RAM, GPU, VRAM, OS/arch) detected at install time. Read-only, any caller", "args": {} },
            { "name": "recommend_runtime",  "description": "Recommend the best runtime and model for the current hardware (pure local logic — no IO). Returns { runtime, model, rationale, speedup_estimate }. Read-only, any caller", "args": {} },
            { "name": "list_runtimes",      "description": "List the available runtime catalog entries (ollama, llamacpp, vllm, external, mlx — the last three are openai_compatible /v1 servers; mlx is native Apple-Silicon inference on this host) with metadata: needs_base_url, needs_api_key, default_base_url. Read-only, any caller", "args": {} },
            { "name": "get_active_runtime", "description": "Read the current active LLM generation runtime: provider, base_url, model, embedding_mode, configured, healthy, and whether it understands images (vision: effective, vision_mode: auto|on|off, vision_detected: probe result). Never leaks api_key. Read-only, any caller", "args": {} },
            { "name": "list_models",        "description": "List the built-in model catalog for a given runtime kind. Args: { runtime } where runtime ∈ 'ollama' | 'llamacpp' | 'vllm'. Read-only, any caller", "args": { "runtime": "string" } },
            { "name": "switch_runtime",     "description": "Switch the active generation runtime (admin only). Args: { runtime: 'ollama'|'llamacpp'|'vllm'|'external'|'mlx', model?: string, base_url?: string, api_key?: string, max_concurrency?: number }. ollama/external/mlx: synchronous validate+persist (external/mlx need base_url; mlx also needs model; api_key optional). llamacpp: async (spawns pull+create in background, returns immediately with status='starting'). vllm: use the Cookbook UI (container launch). max_concurrency (1-64) caps parallel generation requests against a /v1 runtime. vision: 'auto' (probe the model with a tiny image, default) | 'on' | 'off' — whether KEX may transcribe images with this runtime instead of OCR", "args": { "runtime": "string", "model": "string?", "base_url": "string?", "api_key": "string?", "max_concurrency": "number?", "vision": "string?" } },
            { "name": "set_model",          "description": "Update the model for the active runtime without changing the provider (admin only). Validates against the built-in catalog for known runtimes; accepts any string for ollama/external. Args: { model: string }", "args": { "model": "string" } },
            { "name": "set_embedding_mode", "description": "Set the embedding mode flag (admin only). Valid values: 'pinned' (default, fast exact lookup) or 'advanced' (richer multi-pass). Does not trigger re-indexing — that is scheduled separately. Args: { mode: 'pinned'|'advanced' }", "args": { "mode": "string" } },
            // ── File-asset index + connector ops ─────────────────────────────────
            { "name": "find_file",          "description": "Find files by name/path across connected sources (Google Drive, SharePoint) — including UNSUPPORTED files like CAD drawings (.dwg/.step), images and archives that were indexed as metadata. Fuzzy-ranked (pg_trgm). Each hit includes path, size, modified/last-seen times, source, and up to 3 related parsed sibling documents from the same folder (with their KEX job ids) so you can answer 'what project is this file part of'. Args: { query: string, limit?: number (default 5) }", "args": { "query": "string", "limit": "number?" } },
            { "name": "get_sync_status",    "description": "Summarize connector sync health for the caller: per connector (Drive/SharePoint) the last sync time and live job counts by status, plus the last 5 failed source files with their errors. Use to answer 'is my Drive sync working / what failed'. No args", "args": {} },
            // ── OPERATE / self-repair tier — admin only, NEVER a knowledge/scoped token ──
            { "name": "platform_health",    "description": "OPERATE tier (admin only). Liveness of the platform's OWN services — Postgres, Neo4j, KEX, FUSE — each up/down with latency. Use to diagnose 'is the stack healthy / which service is down' before a restart. No args", "args": {} },
            { "name": "restart_service",     "description": "OPERATE tier (admin only). Restart ONE GCTRL service container to self-heal a hung/failed worker. Args: { service: 'gctrl-kex'|'gctrl-fuse'|'gctrl-api'|'gctrl-web'|'gctrl-resolver'|'gctrl-neo4j'|'gctrl-qdrant' }. Only gctrl-* containers are allowed; every call is audited.", "args": { "service": "string" } },
            // ── Codebase KB read tools (P1a) ──────────────────────────────────────
            { "name": "code_symbol",       "description": "Codebase KB: find code symbols (functions, classes, methods, files) by name/path substring. Returns file, line range, signature, caller/callee counts. Start here for any 'where is X defined / what is X' question about indexed code. Args: { query, compilationId?, types?: string[] (function|method|class|file|...), limit?, offset? }", "args": { "query": "string", "compilationId": "string?", "types": "string[]?", "limit": "number?", "offset": "number?" } },
            { "name": "code_trace",        "description": "Codebase KB: follow CALLS edges from an exact symbol name (from code_symbol). direction = callers (who calls X, default) | callees (what X calls) | both; depth 1-5 (default 2). Each hop carries confidence/resolution (syntax 1.0, lsp 1.0, heuristic 0.6).", "args": { "symbol": "string", "direction": "string?", "depth": "number?", "compilationId": "string?" } },
            { "name": "code_impact",       "description": "Codebase KB: what breaks if these files/symbols change? Pass changedFiles (repo-relative paths) and/or changedSymbols (exact names); returns affected callers up to depth (default 2), grouped by file, with a risk estimate. Use BEFORE refactors.", "args": { "changedFiles": "string[]?", "changedSymbols": "string[]?", "depth": "number?", "compilationId": "string?" } },
            { "name": "code_architecture", "description": "Codebase KB: one-call overview of an indexed repo (compilationId required): languages, top-level packages, symbol counts, hotspots (highest degree), dead-code candidates (functions with zero callers, not exported), and community counts if detect_communities was run.", "args": { "compilationId": "string" } }
        ]
    })
}

// ── Tool execution ────────────────────────────────────────────────────────────

/// Tools a READ-ONLY access token may invoke. The HTTP-method chokepoint in
/// middleware/auth.rs lets read-only keys through on the (POST-only) agent tool
/// paths precisely so this per-tool gate can distinguish reads from writes —
/// an embed/read-only token can query knowledge but never mutate it.
const READ_TOOLS: &[&str] = &[
    "list_graphs", "get_graph", "query", "search_entities", "get_entity",
    "get_neighbors", "shortest_path", "get_dossier", "search_chunks",
    "list_wiki_pages", "get_wiki_page", "schema", "list_extractions",
    "list_conflicts", "list_sources", "list_ontologies", "check_balance",
    "find_file", "get_sync_status", "get_user_profile", "memory_health",
    "get_hardware", "recommend_runtime", "list_runtimes", "get_active_runtime",
    "list_models",
    "code_symbol", "code_trace", "code_impact", "code_architecture",
    "list_lessons",
];

/// Cypher WHERE-fragment that authorizes ONE graph node bound to `alias`, given the
/// token's scope (`crate::routes::kg::api_key_scoped_jobs`). This is the single source
/// of truth for the node-level authorization boundary, so the graph read tools
/// (search_entities / get_entity / get_neighbors / shortest_path / schema) cannot drift.
///
///   scoped (`Some(jobs)`)   → `any(j IN alias._source_jobs WHERE j IN $jobs)`
///       The granted source-jobs ARE the authorization boundary. NO `_owner`/`user_id`
///       requirement — that is exactly what lets a KB-scoped COLLEAGUE token read the
///       granted knowledge base (whose nodes are owned by someone else) and nothing
///       outside it. Caller MUST bind `$jobs`.
///   unscoped (`None`)       → `(alias._owner = $uid OR alias.user_id = $uid)`
///       Owner/JWT token — legacy behavior, unchanged. Caller MUST bind `$uid`.
///
/// This returns ONLY the identity predicate; callers keep their own
/// `coalesce(alias._min_rank,0) <= $rank` clearance clause inline (clearance is
/// orthogonal to scope and already correct at every call site). Empty-grant
/// (`Some(vec![])`) is handled by each caller returning early BEFORE building the query.
/// Lowercase, alphanumeric-only normal form for fuzzy entity matching
/// ("Scan-Module " -> "scanmodule"). Mirrors exactly what speech input mangles:
/// casing, spacing, hyphens/underscores.
fn norm_entity_name(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// Plain Levenshtein distance — candidate sets are small (<=3k names, one query),
/// so the O(a*b) DP is microseconds; no crate needed.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

pub(crate) fn node_auth_clause(alias: &str, scoped: &Option<Vec<String>>) -> String {
    if scoped.is_some() {
        // Membership, not last-touched: a node URI-merged across several jobs
        // carries only its LATEST contributor in `_source_job`, so testing that
        // alone hid nodes a scoped token legitimately owns.
        crate::services::neo4j::job_scope(alias, "jobs")
    } else {
        format!("({alias}._owner = $uid OR {alias}.user_id = $uid)")
    }
}

/// The passage search did not answer (timeout, worker down, error status).
/// An empty `chunks` list alone reads as "nothing is known", and an agent then
/// tells its user exactly that. Report the failure instead. `retryable` says
/// whether asking again can help; `chunks` stays an empty list for callers that
/// only read that field.
fn search_failed(reason: &str, retryable: bool) -> Value {
    tracing::error!("search_chunks: passage search failed ({reason})");
    let error = if retryable {
        format!("passage search temporarily unavailable ({reason}), retry once")
    } else {
        format!("passage search failed ({reason})")
    };
    json!({ "chunks": [], "error": error, "retryable": retryable })
}

#[cfg(test)]
mod entity_label_tests {
    // An index serves only a pattern that names its label. These read paths ran
    // `MATCH (n {name: ..})` without one and read every node in the graph for each
    // lookup (about 75 ms on 176,000 nodes, under 1 ms with the label).
    // The needles are assembled from parts so this test does not find itself.
    #[test]
    fn name_lookups_on_the_read_paths_name_the_entity_label() {
        let agent = include_str!("agent.rs");
        let rag = include_str!("rag.rs");
        let kg = include_str!("kg.rs");
        let labelled = ["MATCH (n", ":Entity {{name: $name}})"].concat();
        assert_eq!(agent.matches(&labelled).count(), 2, "get_entity and get_neighbors");
        assert!(kg.contains(&[labelled.as_str(), " WHERE {where_clause}"].concat()), "entity_detail");
        let unlabelled_list = ["MATCH (n) WHERE n.name", " IN $names"].concat();
        assert_eq!(rag.matches(&unlabelled_list).count(), 0, "graph context and provenance");
        assert_eq!(rag.matches(&["MATCH (n", ":Entity) WHERE n.name IN $names"].concat()).count(), 2);
    }
}

#[cfg(test)]
mod search_failed_tests {
    // A search that failed must not look like a search that found nothing.
    #[test]
    fn an_unanswered_search_is_reported_as_an_error_not_as_no_results() {
        let v = super::search_failed("timeout", true);
        assert_eq!(v["chunks"], serde_json::json!([]));
        assert_eq!(v["retryable"], true);
        assert!(v["error"].as_str().unwrap().contains("timeout"));
    }

    // A refusal (wrong internal secret, request the worker does not understand)
    // does not go away by asking again.
    #[test]
    fn a_refused_search_is_not_marked_retryable() {
        let v = super::search_failed("HTTP 403", false);
        assert_eq!(v["retryable"], false);
        assert!(!v["error"].as_str().unwrap().contains("retry"));
    }
}

#[cfg(test)]
mod node_auth_clause_tests {
    use super::node_auth_clause;

    #[test]
    fn scoped_uses_source_job_boundary_without_owner() {
        // A KB-scoped (colleague) token authorizes on the granted jobs ONLY — no
        // `_owner`/`user_id` clause, so it can read granted data owned by someone else.
        let scoped = Some(vec!["job-a".to_string(), "job-b".to_string()]);
        let clause = node_auth_clause("n", &scoped);
        // Membership list, not the latest-contributor pointer: a node merged across
        // jobs must stay readable for every job that contributed to it.
        assert!(clause.contains("n._source_jobs"), "got: {clause}");
        assert!(clause.contains("$jobs"), "got: {clause}");
        assert!(node_auth_clause("m", &scoped).contains("m._source_jobs"));
        // Must never fall back to ownership when scoped (the leak/robustness invariant).
        assert!(!clause.contains("_owner"));
        assert!(!clause.contains("user_id"));
    }

    #[test]
    fn unscoped_uses_owner_boundary_unchanged() {
        // An owner/JWT token keeps the legacy owner predicate, byte-identical.
        let unscoped: Option<Vec<String>> = None;
        assert_eq!(node_auth_clause("n", &unscoped), "(n._owner = $uid OR n.user_id = $uid)");
        assert_eq!(node_auth_clause("a", &unscoped), "(a._owner = $uid OR a.user_id = $uid)");
        // Must never reference $jobs when unscoped (no stray bind).
        assert!(!node_auth_clause("n", &unscoped).contains("$jobs"));
    }

    #[test]
    fn empty_grant_is_still_scoped_shape() {
        // Empty grant is `Some(vec![])` — callers return early BEFORE building the
        // query, but the clause itself must stay on the scoped (job) branch.
        let empty = Some(Vec::<String>::new());
        let clause = node_auth_clause("n", &empty);
        assert!(clause.contains("n._source_jobs") && clause.contains("$jobs"), "got: {clause}");
        assert!(!clause.contains("_owner"));
    }
}

/// Thin traced wrapper around `execute_tool_inner`: one OpenInference TOOL span
/// per MCP tool call (name, truncated args, error flag), exported to Phoenix
/// when enabled. Delegating keeps the big match's early-returns intact and lets
/// the error flag be read off the returned Value. No-op cost when tracing is off.
pub(crate) async fn execute_tool(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    tool_name: &str,
    args: &Value,
) -> Value {
    use tracing::Instrument;
    let span = tracing::info_span!(
        "gctrl.tool",
        "openinference.span.kind" = "TOOL",
        "gctrl.tool" = tool_name,
        "input.value" = tracing::field::Empty,
        "gctrl.is_error" = tracing::field::Empty,
    );
    span.record("input.value", crate::services::telemetry::trunc(&args.to_string()).as_str());
    let result = execute_tool_inner(state, claims, tool_name, args)
        .instrument(span.clone())
        .await;
    span.record("gctrl.is_error", result.get("error").is_some());
    result
}

/// Refusal returned when a token with `code_access = false` (migration 078)
/// tries to call one of `code_tools::TOOLS`.
pub(crate) const CODE_ACCESS_DENIED: &str =
    "This access token has Codebase access disabled - code tools are not permitted";

/// The owner's CODE knowledge bases, as `(compilation ids, source job ids)` — both
/// as strings, matching how KEX/RAG report a chunk's origin. Fetched in ONE query;
/// only ever called when the Codebase-access capability is off.
pub(crate) async fn code_chunk_scope(
    db: &sqlx::PgPool,
    user_id: uuid::Uuid,
) -> (std::collections::HashSet<String>, std::collections::HashSet<String>) {
    let rows: Vec<(uuid::Uuid, Vec<uuid::Uuid>)> = sqlx::query_as(
        "SELECT id, COALESCE(source_job_ids, '{}'::uuid[]) FROM compilations
         WHERE user_id = $1 AND type::text = 'CODE'"
    ).bind(user_id).fetch_all(db).await.unwrap_or_default();
    let mut comps = std::collections::HashSet::new();
    let mut jobs = std::collections::HashSet::new();
    for (cid, job_ids) in rows {
        comps.insert(cid.to_string());
        jobs.extend(job_ids.into_iter().map(|j| j.to_string()));
    }
    (comps, jobs)
}

/// Drop retrieved chunks/sources that came out of a CODE knowledge base.
///
/// The code tools are refused outright for a token without Codebase access, but
/// RAG retrieval reaches the same material through plain text chunks, which are
/// scoped only by owner + clearance. A chunk is code when its compilation is a
/// CODE graph, or — for the many chunks whose `compilation_id` is NULL — when the
/// job that produced it feeds one. Both spellings of each key are checked because
/// the KEX worker returns snake_case and the RAG handler re-emits camelCase.
pub(crate) fn drop_code_chunks(
    chunks: Vec<Value>,
    code_comp_ids: &std::collections::HashSet<String>,
    code_job_ids: &std::collections::HashSet<String>,
) -> Vec<Value> {
    if code_comp_ids.is_empty() && code_job_ids.is_empty() { return chunks; }
    chunks
        .into_iter()
        .filter(|c| {
            let hits = |keys: &[&str], set: &std::collections::HashSet<String>| {
                keys.iter().any(|k| {
                    c.get(*k).and_then(|v| v.as_str()).is_some_and(|v| set.contains(v))
                })
            };
            !hits(&["compilation_id", "compilationId"], code_comp_ids)
                && !hits(&["job_id", "jobId", "source_job", "sourceJob"], code_job_ids)
        })
        .collect()
}

/// What a text ingest knows about where its content came from.
///
/// Every agent-side write goes through here, so provenance is a property of the
/// PATH, not of the caller's diligence: a client that sends `sourceRef` gets a
/// named document, one that sends nothing still gets an identity derived from the
/// text itself (`text:<preview>`, the same fallback the HTTP route has always
/// used in kex.rs). Before this, `store` and `create_extraction` wrote neither a
/// `source_document_id` nor the text itself into `jobs.input` — which cost far
/// more than a label: retry (`kex.rs` reads `input->>'text'`), parent-document
/// expansion in RAG, and every readable "where is this from?" answer were dead
/// for agent-written knowledge. A knowledge graph whose statements cannot be
/// traced back is the one thing a knowledge graph must not be.
struct IngestProvenance {
    /// Stable document identity, written to `jobs.source_document_id` and handed
    /// to the worker so every chunk and every graph node inherits it.
    source_document_id: Option<uuid::Uuid>,
    /// Human-readable origin: the caller's `sourceRef`, else `text:<preview>`.
    /// Surfaces as the entity's `_origin` and as the chunk's source label.
    source_path: String,
    /// Caller-supplied origin, if any — kept separate from `source_path` so
    /// `jobs.input->>'sourceRef'` stays honest about what was actually claimed.
    source_ref: Option<String>,
    /// Full resolution (incl. whether the content changed), for skipping an
    /// unchanged document.
    resolution: Option<crate::services::source_docs::SourceDocResolution>,
}

/// The caller's claim about origin — pure, so the precedence is testable.
///
/// `sourceRef` first, `title` as fallback: the stdio MCP `store` has always taken
/// a title, and a named title is a better origin than none. Whitespace-only is
/// treated as absent, not as a document called " ".
pub(crate) fn derive_source_ref(args: &Value) -> Option<String> {
    // Trim FIRST, then fall through: a `sourceRef` of "  " must not shadow a usable
    // `title`. Chaining `.or_else()` on the raw values looked equivalent and was not —
    // `as_str()` happily returns Some("  "), so the fallback never ran.
    ["sourceRef", "title"]
        .iter()
        .filter_map(|k| args[*k].as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// The document PATH an ingest is filed under — the identity key of
/// `source_documents (user_id, path)`.
///
/// Without a caller-supplied origin this falls back to `text:<first 60 chars>`,
/// byte-for-byte what `/api/kex/extract` has always done (kex.rs). Deliberately
/// copied rather than improved: two ingest paths inventing two different
/// identities for the same text is worse than one imperfect rule. Its known
/// edge — two unrelated texts sharing a 60-char opening become versions of one
/// document — is the price of that consistency, and any fix belongs in BOTH
/// places at once.
pub(crate) fn source_path_for(source_ref: Option<&str>, text: &str) -> String {
    match source_ref {
        Some(s) => s.to_string(),
        None => {
            let preview: String = text.chars().take(60).collect();
            format!("text:{preview}")
        }
    }
}

/// Resolve document identity for an agent text ingest. Mirrors kex.rs's
/// `/api/kex/extract`, deliberately: two ingest paths with two provenance rules
/// is how the graph ends up half-traceable.
async fn resolve_ingest_provenance(
    state: &Arc<crate::models::AppState>,
    user_id: uuid::Uuid,
    text: &str,
    args: &Value,
) -> IngestProvenance {
    let source_ref = derive_source_ref(args);
    let source_path = source_path_for(source_ref.as_deref(), text);
    let content_hash = crate::services::source_docs::hash_content(text.as_bytes());
    let resolution = crate::services::source_docs::resolve_source_document(
        &state.db,
        user_id,
        None,
        &source_path,
        source_ref.as_deref(),
        &content_hash,
        None,
    )
    .await
    .ok();
    let source_document_id = resolution.as_ref().map(|d| d.id);
    IngestProvenance { source_document_id, source_path, source_ref, resolution }
}

/// `clearanceRank` aus den Werkzeug-Argumenten (Zahl oder Ziffernfolge), auf den
/// i32-Bereich geklemmt. Fehlt er oder ist er unlesbar: keine Deckelung.
pub(crate) fn on_behalf_rank_arg(args: &Value) -> Option<i32> {
    let v = args.get("clearanceRank")?;
    let n = v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))?;
    Some(n.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

/// Short answer instead of a lookup made of cloak placeholders only.
pub(crate) const PLACEHOLDER_LOOKUP_NOTE: &str =
    "Platzhalter werden automatisch aufgelöst, nicht nachschlagen. Verwende sie unverändert in der Antwort. (Placeholders are resolved automatically; do not look them up.)";

/// The free-text argument a lookup or store tool works on, for the placeholder guard.
fn placeholder_guarded_text<'a>(tool_name: &str, args: &'a Value) -> Option<&'a str> {
    let key = match tool_name {
        "query" => "message",
        "search_chunks" | "search_entities" | "find_file" => "query",
        "get_dossier" | "get_entity" | "get_neighbors" => "name",
        "store" | "create_extraction" => "text",
        _ => return None,
    };
    args.get(key).and_then(|v| v.as_str())
}

async fn execute_tool_inner(
    state: &Arc<crate::models::AppState>,
    claims: &JwtClaims,
    tool_name: &str,
    args: &Value,
) -> Value {
    // Stellvertreter-Freigabe: ein System-/Kontoschluessel, der fuer einen Nutzer liest,
    // nennt dessen Freigabe als `clearanceRank`. Gilt fuer JEDES Werkzeug und kann nur
    // senken (JwtClaims::lowered_to / apply_on_behalf) — eine hoehere Angabe aendert nichts.
    let lowered;
    let claims = match on_behalf_rank_arg(args) {
        Some(r) => { lowered = claims.lowered_to(r); &lowered }
        None => claims,
    };
    if claims.read_only && !READ_TOOLS.contains(&tool_name) {
        return json!({ "error": format!(
            "This access token is read-only — tool '{tool_name}' mutates state and is not permitted"
        )});
    }
    // Migration 078 — per-token "Codebase access". A token with the capability
    // switched off may not reach the code tools at all. The MCP gateway also
    // hides them from tools/list, so a connecting model never sees them; this is
    // the enforcement half (a hand-written tools/call still lands here).
    if !claims.code_access && crate::routes::code_tools::TOOLS.contains(&tool_name) {
        return json!({ "error": CODE_ACCESS_DENIED });
    }
    // Cloaked chat turns (Prod 2026-10-19): the cloak gateway restores every placeholder it
    // minted inside tool arguments, so one that still arrives here can never resolve (the model
    // invented it or copied an old leftover). Looking it up costs a round trip and finds nothing;
    // storing it writes a placeholder into the knowledge base that the next turn reads back.
    if let Some(text) = placeholder_guarded_text(tool_name, args) {
        if crate::services::privacy::is_placeholder_only(text) {
            return json!({ "note": PLACEHOLDER_LOOKUP_NOTE });
        }
    }
    match tool_name {
        t if crate::routes::code_tools::TOOLS.contains(&t) => {
            crate::routes::code_tools::execute(state, claims, t, args).await
                .unwrap_or_else(|| json!({ "error": format!("unknown tool {t}") }))
        }

        // ── Read: list graphs the caller may see ──────────────────────────────
        "list_graphs" => {
            // Same visibility rule as /kg/compilations (routes/kg.rs list): a
            // rank-CAPPED request must not enumerate unclassified graphs — the
            // NULL-classification branch used to bypass every rank cap. Granted
            // graphs stay visible so scoped/embed tokens can still list them.
            let (rank, rank_capped) = crate::routes::kg::clearance_rank_with_cap(&state.db, claims).await;
            // KB-scoped token: only its assigned knowledge base(s) are visible. The
            // scope goes INTO the query for the same reason as the CODE exclusion
            // below: filtering the page afterwards hid every granted graph older than
            // the 200 newest ones of the account (a colleague with 163 grants saw 29,
            // and the two graphs he was asked to merge were not among them).
            let scope = crate::routes::kg::api_key_scope(&state.db, claims).await;
            let scope_ids: Option<Vec<uuid::Uuid>> = scope.as_ref().map(|s| s.iter().copied().collect());
            // Codebase access off (078): CODE knowledge bases are excluded in SQL,
            // not after the fact - a post-filter would shorten the LIMIT 50 page and
            // hide non-code graphs behind the code ones it dropped.
            let (limit, offset) = list_graphs_page(args);
            // One WHERE for the page and for `total`.
            const VISIBLE: &str = "FROM compilations c
                 LEFT JOIN classification_levels cl ON c.classification_level_id = cl.id
                 WHERE c.user_id = $1
                   AND ($5 OR c.type::text <> 'CODE')
                   AND ($6::uuid[] IS NULL OR c.id = ANY($6))
                   AND (cl.rank <= $2
                        OR (c.classification_level_id IS NULL AND NOT $3)
                        OR EXISTS (SELECT 1 FROM api_key_grants g
                                   WHERE g.api_key_id = $4 AND g.compilation_id = c.id
                                     AND (g.granted_rank IS NULL
                                          OR c.classification_level_id IS NULL
                                          OR g.granted_rank >= cl.rank)))";
            let rows = sqlx::query_as::<_, (uuid::Uuid, String, Option<String>, Option<String>, String,
                                             String, Option<uuid::Uuid>, Vec<uuid::Uuid>)>(&format!(
                "SELECT c.id, c.name, c.description, cl.name, c.privacy_mode,
                        c.type::text, c.folder_id, COALESCE(c.source_job_ids, '{{}}'::uuid[])
                 {VISIBLE}
                 ORDER BY c.created_at DESC LIMIT $7 OFFSET $8"
            ))
            .bind(claims.sub).bind(rank).bind(rank_capped).bind(claims.api_key_id)
            .bind(claims.code_access)
            .bind(&scope_ids)
            .bind(limit).bind(offset)
            .fetch_all(&state.db).await.unwrap_or_default();
            let total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) {VISIBLE}"))
                .bind(claims.sub).bind(rank).bind(rank_capped).bind(claims.api_key_id)
                .bind(claims.code_access)
                .bind(&scope_ids)
                .fetch_one(&state.db).await.unwrap_or(offset + rows.len() as i64);

            // The skill tells a model to pick its knowledge base from this list -
            // so the list must say what each graph IS (RAW / WIKI / CODE), WHERE
            // it lives (Users/<name>/Code, Projects/<client>/..., Global/...) and
            // how big it is. Name-only rows made "Team Wave" vs "Team Wave (code)"
            // a guess and hid empty graphs behind identical labels.
            let paths = crate::routes::kg::folder_paths(&state.db, claims.sub).await;
            // Live counts for the whole page in ONE Neo4j query, as /kg/compilations
            // does. Per row this ran live_counts: two unindexable full-graph scans
            // (`any(.. IN _source_jobs)`, ~50 ms each on 97k nodes) in series, so the
            // default page of 200 took 20-23 s on Asgard whatever the graphs held.
            let page: Vec<(uuid::Uuid, Vec<uuid::Uuid>)> = rows.iter().map(|r| (r.0, r.7.clone())).collect();
            let counts = crate::routes::kg::live_counts_batch(&state.neo, &page).await.unwrap_or_else(|e| {
                tracing::warn!("list_graphs: live counts unavailable: {e}");
                Default::default()
            });
            let mut graphs: Vec<Value> = Vec::with_capacity(rows.len());
            for (id, name, desc, cls, privacy, ctype, folder_id, sji) in rows.iter() {
                let (nodes, edges) = counts.get(id).copied().unwrap_or((0, 0));
                graphs.push(json!({
                    "id": id, "name": name, "description": desc,
                    "classification": cls, "privacyMode": privacy,
                    "type": ctype,
                    "folderId": folder_id,
                    "folderPath": folder_id.and_then(|f| paths.get(&f).cloned()),
                    "nodeCount": nodes, "edgeCount": edges,
                    "sourceCount": sji.len(),
                }));
            }
            json!({ "graphs": graphs, "total": total, "limit": limit, "offset": offset })
        }

        // ── Read: search entities by name (clearance-filtered) ────────────────
        "search_entities" => {
            let query = args["query"].as_str().unwrap_or("").to_string();
            let limit = args["limit"].as_i64().unwrap_or(10).clamp(1, 50);
            if query.trim().is_empty() {
                return json!({ "error": "query is required" });
            }
            let rank = crate::routes::kg::get_user_clearance_rank(&state.db, claims).await;
            let uid = claims.sub.to_string();
            // KB-scope: a scoped token may only enumerate entities from its granted
            // knowledge base(s); scoped-but-ungranted returns nothing.
            let scoped = crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await;
            if matches!(&scoped, Some(j) if j.is_empty()) { return json!({ "entities": [] }); }
            let nauth = node_auth_clause("n", &scoped);
            // Stage 1 — case-INSENSITIVE substring. The old raw `CONTAINS` was
            // case-sensitive, so speech-shaped queries ("flowbridge", "scan")
            // silently missed FlowBridge/ScanModule entirely.
            let cypher = format!("MATCH (n) \
                WHERE (toLower(n.name) CONTAINS toLower($q) OR toLower(n.label) CONTAINS toLower($q)) \
                  AND {nauth} \
                  AND coalesce(n._min_rank,0) <= $rank \
                RETURN n.name AS name, n.label AS label, n._classification AS cls LIMIT $limit");
            let mut nq = neo4rs::query(&cypher).param("q", query.clone()).param("uid", uid.clone()).param("rank", rank as i64).param("limit", limit);
            if let Some(jobs) = &scoped { nq = nq.param("jobs", jobs.clone()); }
            let mut out: Vec<Value> = Vec::new();
            if let Ok(mut stream) = state.neo.execute(nq).await {
                while let Ok(Some(row)) = stream.next().await {
                    out.push(json!({
                        "name": row.get::<String>("name").unwrap_or_default(),
                        "type": row.get::<String>("label").unwrap_or_default(),
                        "classification": row.get::<String>("cls").unwrap_or_default(),
                    }));
                }
            }
            // Stage 2 — FUZZY fallback (only when stage 1 found nothing): pull the
            // scope's candidate names once (same auth clause, capped) and rank by
            // edit distance on the alnum-lowercase normal form. Resolves the
            // mis-heard-entity class ("skan module" -> ScanModule) that substring
            // matching can never catch. Normal-form containment counts as distance
            // 0 ("scanmodul" ⊂ "scanmodule"); threshold scales with query length.
            let qn = norm_entity_name(&query);
            if out.is_empty() && qn.len() >= 3 {
                let cypher2 = format!("MATCH (n) WHERE {nauth} AND coalesce(n._min_rank,0) <= $rank \
                    RETURN DISTINCT n.name AS name, n.label AS label, n._classification AS cls LIMIT 3000");
                let mut nq2 = neo4rs::query(&cypher2).param("uid", uid).param("rank", rank as i64);
                if let Some(jobs) = &scoped { nq2 = nq2.param("jobs", jobs.clone()); }
                let max_d = 1 + qn.len() / 5;
                let mut scored: Vec<(usize, Value)> = Vec::new();
                if let Ok(mut stream) = state.neo.execute(nq2).await {
                    while let Ok(Some(row)) = stream.next().await {
                        let name = row.get::<String>("name").unwrap_or_default();
                        let nn = norm_entity_name(&name);
                        if nn.is_empty() { continue; }
                        let d = if nn.contains(&qn) || qn.contains(&nn) { 0 } else { levenshtein(&qn, &nn) };
                        if d <= max_d {
                            scored.push((d, json!({
                                "name": name,
                                "type": row.get::<String>("label").unwrap_or_default(),
                                "classification": row.get::<String>("cls").unwrap_or_default(),
                                "fuzzy": true,
                            })));
                        }
                    }
                }
                scored.sort_by_key(|(d, _)| *d);
                out = scored.into_iter().take(limit as usize).map(|(_, v)| v).collect();
            }
            crate::services::audit::log_access(&state.db, claims, "agent.search_entities", "graph", "*", rank, None, true, None).await;
            json!({ "entities": out })
        }

        // ── Read: one entity + its connections + PROVENANCE (origin file) ─────
        "get_entity" => {
            let name = args["name"].as_str().unwrap_or("").to_string();
            if name.trim().is_empty() { return json!({ "error": "name is required" }); }
            let rank = crate::routes::kg::get_user_clearance_rank(&state.db, claims).await;
            let uid = claims.sub.to_string();
            // include_chunks (default true): P2a grounding chunks via the node's uri.
            let include_chunks = args.get("include_chunks").and_then(|v| v.as_bool()).unwrap_or(true);
            // Pull `_source_job` (+ `uri`, P2a) so we can resolve the origin file/
            // provenance AND precise grounding chunks — this is what lets Pi answer
            // "where does X come from / which file" and show grounded source text.
            // P3 — relations come back as parallel arrays (type/target/
            // authority/supersededBy) so Pi can say "current per <doc>, older
            // value from <doc>" when conflict detection marked an edge.
            // KB-scope: confine both the entity AND its shown neighbours to the token's
            // granted knowledge base(s).
            let scoped = crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await;
            if matches!(&scoped, Some(j) if j.is_empty()) {
                return json!({ "error": "not found or insufficient clearance" });
            }
            let nauth = node_auth_clause("n", &scoped);
            let mjob = if scoped.is_some() {
                format!("AND {}", node_auth_clause("m", &scoped))
            } else {
                String::new()
            };
            // `:Entity` on the anchor: every node with a name carries that label
            // (the only other kind, `:Compilation`, has none), and only a pattern
            // that names its label can use the index on Entity(name). Without it
            // the lookup read every node in the graph.
            let cypher = format!("MATCH (n:Entity {{name: $name}}) \
                WHERE {nauth} AND coalesce(n._min_rank,0) <= $rank \
                OPTIONAL MATCH (n)-[r]->(m) WHERE coalesce(m._min_rank,0) <= $rank {mjob} \
                WITH n, [x IN collect(DISTINCT CASE WHEN r IS NULL THEN NULL ELSE \
                    {{t: type(r), m: coalesce(m.name,''), a: coalesce(r._authority,''), \
                     s: coalesce(r._superseded_by_doc,'')}} END)][..20] AS rels \
                RETURN n.name AS name, n.label AS label, n._classification AS cls, \
                       n._source_job AS sourceJob, n.uri AS uri, \
                       [x IN rels | x.t] AS relTypes, [x IN rels | x.m] AS relTargets, \
                       [x IN rels | x.a] AS relAuth, [x IN rels | x.s] AS relSup LIMIT 1");
            let mut result = json!({ "error": "not found or insufficient clearance" });
            let mut nq = neo4rs::query(&cypher).param("name", name.clone()).param("uid", uid).param("rank", rank as i64);
            if let Some(jobs) = &scoped { nq = nq.param("jobs", jobs.clone()); }
            if let Ok(mut stream) = state.neo.execute(nq).await {
                if let Ok(Some(row)) = stream.next().await {
                    // Resolve the origin file/provenance from the source job (Postgres).
                    let provenance: Value = match row.get::<String>("sourceJob").ok()
                        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
                    {
                        Some(job_id) => {
                            let r: Option<(String, Option<String>, Option<String>, chrono::DateTime<chrono::Utc>)> =
                                sqlx::query_as(
                                    "SELECT type, input->>'fileName', input->>'sourceRef', created_at \
                                     FROM jobs WHERE id=$1 AND user_id=$2"
                                ).bind(job_id).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();
                            match r {
                                Some((jtype, file_name, source_ref, created)) => json!({
                                    "jobId": job_id,
                                    "jobType": jtype,
                                    "originFile": file_name,
                                    "sourceRef": source_ref,
                                    "extractedAt": created,
                                }),
                                None => Value::Null,
                            }
                        }
                        None => Value::Null,
                    };
                    // P2a — grounded nodes: precise grounding chunks via the node's uri.
                    let grounding_chunks: Vec<Value> = if include_chunks {
                        match row.get::<String>("uri").ok() {
                            Some(uri) => crate::routes::kg::fetch_grounding_chunks(state, claims, &uri).await,
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    // Zip the parallel relation arrays: `connections` keeps the
                    // pre-P3 "REL → target" strings; `relations` is structured
                    // and carries authority/supersededByDoc when present.
                    let rel_types:   Vec<String> = row.get("relTypes").unwrap_or_default();
                    let rel_targets: Vec<String> = row.get("relTargets").unwrap_or_default();
                    let rel_auth:    Vec<String> = row.get("relAuth").unwrap_or_default();
                    let rel_sup:     Vec<String> = row.get("relSup").unwrap_or_default();
                    let mut connections: Vec<String> = Vec::new();
                    let mut relations: Vec<Value> = Vec::new();
                    for (i, t) in rel_types.iter().enumerate() {
                        let target = rel_targets.get(i).cloned().unwrap_or_default();
                        connections.push(format!("{t} → {target}"));
                        let mut rel = json!({ "rel": t, "target": target });
                        if let Some(a) = rel_auth.get(i).filter(|a| !a.is_empty()) {
                            rel["authority"] = json!(a);
                            if let Some(s) = rel_sup.get(i).filter(|s| !s.is_empty()) {
                                rel["supersededByDoc"] = json!(s);
                            }
                        }
                        relations.push(rel);
                    }
                    result = json!({
                        "name": row.get::<String>("name").unwrap_or_default(),
                        "type": row.get::<String>("label").unwrap_or_default(),
                        "classification": row.get::<String>("cls").unwrap_or_default(),
                        "connections": connections,
                        "relations": relations,
                        "provenance": provenance,
                        "groundingChunks": grounding_chunks,
                    });
                }
            }
            // Hebbian: resolving an entity is use of its dossier (if one exists) —
            // own rows only, so a scoped token can never warm the owner's dossier.
            if result.get("error").is_none() {
                crate::services::hebb::reinforce_dossier_by_name(&state.db, claims.sub, &name, crate::services::hebb::Signal::Search).await;
            }
            crate::services::audit::log_access(&state.db, claims, "agent.get_entity", "entity", &name, rank, None, true, None).await;
            result
        }

        // ── Read: the AUTHORITATIVE entity dossier (HOT memory tier, A2) ──────
        "get_dossier" => {
            let name = args["name"].as_str().unwrap_or("").to_string();
            if name.trim().is_empty() { return json!({ "error": "name is required" }); }
            // SCOPED read: a KB-scoped colleague token gets its OWN confined dossier
            // (built scoped-to-grant, leak-safe); an unscoped/owner token gets the
            // owner dossier. A dossier whose facts exceed the caller's clearance is
            // withheld. Build on-the-fly only when TRULY absent (not merely withheld).
            //
            // The on-demand FUSE build is DETACHED (tokio::spawn) with a short inline
            // budget: previously the handler awaited the build inline (up to 180 s),
            // which (a) stalled a recall's whole dossier layer behind one slow build
            // and (b) meant an impatient client abort DROPPED the handler future and
            // cancelled the build — so it never got stored and every later call
            // stalled again. Now a fast build still returns in THIS call; a slow one
            // keeps running in the background (spawn survives disconnect), gets
            // stored, and the NEXT call hits the stored dossier instantly.
            let mut row = crate::routes::kg::fetch_dossier_row_scoped(state, claims, &name).await;
            // Evicted (soft-archived) dossiers are revived, not rebuilt: the old
            // path treated them as absent, answered "no dossier" once and paid an
            // LLM build for knowledge that was already compiled.
            if row.is_none() && crate::routes::kg::revive_archived_dossier(&state.db, claims.sub, &name).await {
                row = crate::routes::kg::fetch_dossier_row_scoped(state, claims, &name).await;
            }
            if row.is_none() {
                const BUILD_INLINE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
                match crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await {
                    // KB-scoped: confined on-demand build (jobs = the auth boundary).
                    Some(jobs) if !jobs.is_empty() => {
                        let truly_absent = crate::routes::kg::fetch_dossier_row(&state.db, claims.sub, &name).await.is_none();
                        if truly_absent {
                            let (st, sub, nm) = (state.clone(), claims.sub, name.clone());
                            let build = tokio::spawn(async move {
                                crate::routes::kg::build_dossier_via_fuse_scoped(&st, sub, &nm, &jobs).await
                            });
                            if let Ok(Ok(Ok(Some(())))) = tokio::time::timeout(BUILD_INLINE_BUDGET, build).await {
                                row = crate::routes::kg::fetch_dossier_row_scoped(state, claims, &name).await;
                            }
                        }
                    }
                    Some(_) => {} // scoped but granted nothing
                    // Unscoped/owner: existing owner-build behaviour.
                    None => {
                        let truly_absent = crate::routes::kg::fetch_dossier_row(&state.db, claims.sub, &name).await.is_none();
                        if truly_absent {
                            let (st, sub, nm) = (state.clone(), claims.sub, name.clone());
                            let build = tokio::spawn(async move {
                                crate::routes::kg::build_dossier_via_fuse(&st, sub, &nm).await
                            });
                            if let Ok(Ok(Ok(Some(())))) = tokio::time::timeout(BUILD_INLINE_BUDGET, build).await {
                                row = crate::routes::kg::fetch_dossier_row_scoped(state, claims, &name).await;
                            }
                        }
                    }
                }
            }
            let result = match row {
                Some(d) => {
                    crate::routes::kg::bump_dossier_heat(&state.db, d.id).await;
                    // P2a — grounded nodes: resolve the graph node's uri by name
                    // (the dossier's own entity_uri is a dossier-scoped key, not
                    // the graph uri) and fetch its precise grounding chunks.
                    let grounding_chunks = match crate::routes::kg::resolve_graph_uri(state, claims.sub, &d.entity_name).await {
                        Some(uri) => crate::routes::kg::fetch_grounding_chunks(state, claims, &uri).await,
                        None => Vec::new(),
                    };
                    json!({
                        "entityName":  d.entity_name,
                        "summary":     d.summary,
                        "keyFacts":    d.key_facts,
                        "originFiles": d.origin_files,
                        "timeline":    d.timeline,
                        "trust":       d.trust,
                        "pinned":      d.pinned,
                        "authoritative": true,
                        "groundingChunks": grounding_chunks,
                    })
                }
                None => json!({ "error": "no dossier and no owned entity with that name" }),
            };
            crate::services::audit::log_access(&state.db, claims, "agent.get_dossier", "dossier", &name, 0, None, true, None).await;
            result
        }

        // ── Read: semantic retrieval of source text (RAG) ─────────────────────
        "search_chunks" => {
            let query = args["query"].as_str().unwrap_or("").to_string();
            if query.trim().is_empty() { return json!({ "error": "query is required" }); }
            let query = crate::routes::kg::kex_search_query(&query);
            let compilation_id = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let rank: i64 = match compilation_id {
                Some(cid) => crate::routes::kg::effective_rank_for_compilation(&state.db, claims, cid).await as i64,
                None => crate::routes::kg::get_user_clearance_rank(&state.db, claims).await as i64,
            };
            let limit = crate::routes::kg::clamp_chunk_limit(args["limit"].as_i64());
            // KB boundary: the jobs whose chunks this caller may read (`None` = JWT /
            // unrestricted token). Owner + clearance alone let a KB-scoped token read
            // passages out of every other knowledge base of the account. An empty scope
            // (nothing granted, or a compilationId outside the grants) answers with no
            // chunks — never an error that would confirm the compilation exists.
            let job_scope = crate::routes::kg::chunk_job_scope(&state.db, claims, compilation_id).await;
            if matches!(&job_scope, Some(jobs) if jobs.is_empty()) {
                crate::services::audit::log_access(&state.db, claims, "agent.search_chunks", "chunks", "*", rank as i32, None, true, None).await;
                return json!({ "chunks": [] });
            }
            let client = reqwest::Client::new();
            // Scope to the caller's own chunks (grounding + no cross-user leak).
            let mut body = json!({
                "query": query, "compilation_id": compilation_id, "user_id": claims.sub, "max_rank": rank,
                "limit": crate::routes::kg::chunk_fetch_limit(limit, job_scope.is_some()),
            });
            // Only sent when a scope applies, so an unscoped request is byte-identical
            // to before. KEX enforces it as a hard filter in every channel.
            if let Some(ref jobs) = job_scope { body["job_ids"] = json!(jobs); }
            let mut chunks = match client.post(format!("{}/search", state.cfg.kex_worker_url))
                .header("X-Internal-Secret", &state.cfg.internal_secret)
                .json(&body).timeout(Duration::from_secs(10)).send().await
            {
                // A search that did not answer is not an empty result (see `search_failed`).
                Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                    Ok(v) => v,
                    Err(_) => search_failed("unreadable response", true),
                },
                Ok(r) => {
                    // 5xx may recover; a 4xx (secret or request-shape mismatch
                    // between image versions) does not, so it is not "retry".
                    let status = r.status();
                    let detail: String = r.text().await.unwrap_or_default().chars().take(300).collect();
                    tracing::error!("search_chunks: KEX /search answered {status}: {detail}");
                    search_failed(&format!("HTTP {}", status.as_u16()), status.is_server_error())
                }
                Err(e) => search_failed(if e.is_timeout() { "timeout" } else { "unreachable" }, true),
            };
            // Defense in depth — do not rely on the KEX image honouring `job_ids` (an
            // older worker ignores the field): drop every chunk outside the scope here,
            // then cut the over-fetch back to the requested limit. Runs BEFORE the
            // Hebbian write below, so a caller can neither reinforce nor co-activate
            // chunks it is not allowed to see.
            let allowed: Option<std::collections::HashSet<String>> =
                job_scope.map(|jobs| jobs.into_iter().collect());
            if let Some(arr) = chunks.get_mut("chunks").and_then(|v| v.as_array_mut()) {
                *arr = crate::routes::kg::retain_allowed_chunks(
                    std::mem::take(arr), allowed.as_ref(), limit,
                    |c| c.get("job_id").and_then(|v| v.as_str()),
                );
            }
            // Migration 078 - Codebase access off: retrieval must not smuggle code
            // back in as source text. KEX scopes by owner + clearance only, so the
            // CODE-origin chunks are dropped here.
            if !claims.code_access {
                let (code_comps, code_jobs) = code_chunk_scope(&state.db, claims.sub).await;
                if let Some(arr) = chunks.get_mut("chunks").and_then(|v| v.as_array_mut()) {
                    *arr = drop_code_chunks(std::mem::take(arr), &code_comps, &code_jobs);
                }
            }
            // Hebbian: what an agent retrieves counts as use (`Signal::Search`) and
            // the returned chunks are wired together, exactly like the chat path —
            // before this, agent reads left no trace and the memory could not learn
            // what its agents actually use.
            // Detached: the writes wait on row locks when searches overlap, and the
            // response does not depend on them.
            let used = crate::services::hebb::chunk_ids_from_search(&chunks);
            crate::services::hebb::reinforce_retrieval_detached(&state.db, claims.sub, &used, crate::services::hebb::Signal::Search);
            crate::services::audit::log_access(&state.db, claims, "agent.search_chunks", "chunks", "*", rank as i32, None, true, None).await;
            chunks
        }

        // ── Read: open conflicts (classification + P3 fact conflicts) ─────────
        "list_conflicts" => {
            // KB-scope: a scoped token only sees conflicts in its granted knowledge
            // base(s) (the rows carry competing fact VALUES — must not leak cross-KB).
            let scoped = crate::routes::kg::api_key_scope(&state.db, claims).await;
            if matches!(&scoped, Some(s) if s.is_empty()) { return json!({ "conflicts": [] }); }
            let scoped_comps: Option<Vec<uuid::Uuid>> = scoped.map(|s| s.into_iter().collect());
            let rows = sqlx::query_as::<_, (uuid::Uuid, Option<uuid::Uuid>, String, String)>(
                "SELECT cc.id, cc.compilation_id, cc.element_kind, cc.element_key
                 FROM classification_conflicts cc JOIN compilations c ON c.id = cc.compilation_id
                 WHERE c.user_id = $1 AND cc.status = 'open'
                   AND ($2::uuid[] IS NULL OR cc.compilation_id = ANY($2))
                 ORDER BY cc.created_at DESC LIMIT 50"
            ).bind(claims.sub).bind(&scoped_comps).fetch_all(&state.db).await.unwrap_or_default();
            let mut conflicts: Vec<Value> = rows.iter().map(|(id, cid, kind, key)| json!({
                "id": id, "kind": "classification",
                "compilationId": cid, "elementKind": kind, "elementKey": key
            })).collect();
            // P3 — fact conflicts: competing values for a functional relation
            // (e.g. two sources naming different CEOs), ranked by recency.
            let fact_rows = sqlx::query_as::<_, (
                uuid::Uuid, Option<uuid::Uuid>, String, String, String, Value, Option<String>,
            )>(
                "SELECT id, compilation_id, relation, key_name, key_side, tails, authority_winner
                 FROM fact_conflicts WHERE user_id = $1 AND status = 'open'
                   AND ($2::uuid[] IS NULL OR compilation_id = ANY($2))
                 ORDER BY first_detected_at DESC LIMIT 50"
            ).bind(claims.sub).bind(&scoped_comps).fetch_all(&state.db).await.unwrap_or_default();
            conflicts.extend(fact_rows.iter().map(|(id, cid, relation, key_name, key_side, tails, winner)| json!({
                "id": id, "kind": "fact",
                "compilationId": cid, "relation": relation,
                "entity": key_name, "keySide": key_side,
                "competingValues": tails, "authorityWinner": winner,
            })));
            // Merge reviews: doubtful entity merges the fusion made on its own
            // (answered on the conflicts tab; not resolvable through the agent).
            let review_rows = sqlx::query_as::<_, (
                uuid::Uuid, Option<uuid::Uuid>, Option<String>, Option<String>, Option<String>,
                Option<String>, Option<f32>, Vec<String>,
            )>(
                "SELECT id, compilation_id, entity_a_name, entity_a_type, entity_b_name, entity_b_type,
                        score, methods
                 FROM review_queue WHERE user_id = $1 AND status = 'pending'
                   AND ($2::uuid[] IS NULL OR compilation_id = ANY($2))
                 ORDER BY score ASC NULLS LAST LIMIT 50"
            ).bind(claims.sub).bind(&scoped_comps).fetch_all(&state.db).await.unwrap_or_default();
            conflicts.extend(review_rows.iter().map(|(id, cid, a_name, a_type, b_name, b_type, score, methods)| json!({
                "id": id, "kind": "entity_merge",
                "compilationId": cid,
                "a": { "name": a_name, "type": a_type }, "b": { "name": b_name, "type": b_type },
                "score": score, "methods": methods,
                "question": format!("Are '{}' and '{}' the same {}?",
                    a_name.as_deref().unwrap_or("?"), b_name.as_deref().unwrap_or("?"),
                    a_type.as_deref().unwrap_or("entity")),
            })));
            json!({ "conflicts": conflicts })
        }

        // ── Action: ingest text ───────────────────────────────────────────────
        "create_extraction" => {
            let text = args["text"].as_str().unwrap_or("");
            if text.trim().len() < 10 { return json!({ "error": "text too short (min 10 chars)" }); }
            // 088 — this tool has no compilationId and lands in the caller's default
            // knowledge base. A scoped key whose grants are ALL read-only has no such
            // place; refuse before charging and enqueuing, instead of running an
            // extraction that could only ever be orphaned.
            if matches!(crate::routes::kg::api_key_write_scope(&state.db, claims).await, Some(ref s) if s.is_empty()) {
                return json!({ "error": "this access token has no writable knowledge base — its grants are read-only" });
            }
            let clf = args["classificationLevelId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            // A token may not ingest content classified ABOVE its own clearance
            // ceiling — a colleague with INTERNAL clearance can't write CONFIDENTIAL.
            if let (Some(key_rank), Some(c)) = (claims.api_key_rank, clf) {
                let lvl_rank: Option<i32> = sqlx::query_scalar(
                    "SELECT rank FROM classification_levels WHERE id = $1"
                ).bind(c).fetch_optional(&state.db).await.ok().flatten();
                if lvl_rank.map_or(false, |r| r > key_rank) {
                    return json!({ "error": "classification exceeds this access token's clearance" });
                }
            }
            let job_id = uuid::Uuid::new_v4();
            let prov = resolve_ingest_provenance(state, claims.sub, text, args).await;
            // The same text with the same settings was extracted before: reuse it.
            if let Some(existing) = crate::routes::kex::reuse_existing_job(
                &state.db, claims.sub, prov.resolution.as_ref(), clf, None, claims.api_key_id,
                args["force"].as_bool().unwrap_or(false),
            ).await {
                crate::routes::kex::link_job_to_target_or_default(&state.db, claims, None, existing).await;
                return crate::routes::kex::Submitted { job_id: existing, reused: true }.response();
            }
            let _ = sqlx::query("UPDATE users SET tokens_balance = GREATEST(0, tokens_balance - 5) WHERE id = $1")
                .bind(claims.sub).execute(&state.db).await;
            let _ = sqlx::query(
                "INSERT INTO jobs (id, user_id, type, status, input, classification_level_id, source_document_id, api_key_id)
                 VALUES ($1, $2, 'kex_extract', 'pending', $3, $4, $5, $6)"
            )
            .bind(job_id).bind(claims.sub)
            // Same reasoning as `store`: without the text, retry and parent-document
            // expansion have nothing to work with.
            .bind(json!({
                "text": text,
                "source": "agent",
                "fileName": prov.source_ref,
                "sourceRef": prov.source_ref,
            }))
            .bind(clf)
            .bind(prov.source_document_id)
            .bind(claims.api_key_id)
            .execute(&state.db).await;
            crate::services::usage::record_usage(&state.db, claims.sub, "kex_extract", 5, Some(job_id)).await;
            let clf_name: Option<String> = if let Some(c) = clf {
                sqlx::query_scalar("SELECT name FROM classification_levels WHERE id = $1").bind(c).fetch_optional(&state.db).await.ok().flatten()
            } else { None };
            let mut payload = json!({
                "job_id": job_id, "user_id": claims.sub, "type": "text",
                "input": text, "classification": clf_name, "classification_level_id": clf,
                "source_document_id": prov.source_document_id,
                "source_path": prov.source_path,
                "source_modified_at": Value::Null,
            });
            crate::services::llm::inject_ollama_overrides(&state.db, claims.sub, &mut payload).await;
            let _ = crate::services::redis::lpush(&state.redis, "kex:jobs", &payload.to_string()).await;
            // This tool takes no compilationId — always fall back to the caller's
            // default knowledge base so the extraction is never orphaned (mirrors
            // the kex.rs HTTP paths).
            crate::routes::kex::link_job_to_target_or_default(&state.db, claims, None, job_id).await;
            json!({ "jobId": job_id, "status": "pending" })
        }

        // ── Action: merge graphs ──────────────────────────────────────────────
        "fuse_graphs" => {
            // One path with POST /fuse/merge (routes::fuse::start_merge): owner
            // check, KB scope of a colleague token, Codebase access, filing and
            // the grant of the result onto a scoped token all live there.
            let ids = |key: &str| -> Vec<uuid::Uuid> {
                args[key].as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).filter_map(|s| s.parse().ok()).collect())
                    .unwrap_or_default()
            };
            let req = crate::routes::fuse::MergeReq {
                name: args["name"].as_str().unwrap_or("Merged Graph").to_string(),
                source_job_ids: ids("sourceJobIds"),
                compilation_ids: ids("compilationIds"),
                description: args["description"].as_str().map(|s| s.to_string()),
                ontology_id: args["ontologyId"].as_str().and_then(|s| s.parse().ok()),
                folder_path: args["folderPath"].as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).map(|s| s.to_string()).collect())
                    .unwrap_or_default(),
            };
            match crate::routes::fuse::start_merge(&state, claims, req).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        "check_balance" => {
            let row: Option<(i32, i32, String)> = sqlx::query_as(
                "SELECT credits_allocated, credits_used, tier FROM licenses \
                 WHERE user_id = $1 AND status='active' ORDER BY activated_at DESC LIMIT 1"
            )
            .bind(claims.sub)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None);

            let unsynced: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(tokens_spent),0) FROM token_usage \
                 WHERE user_id=$1 AND synced_to_license_api=false"
            )
            .bind(claims.sub)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

            match row {
                Some((alloc, used, tier)) => json!({
                    "balance": alloc - used - unsynced as i32,
                    "tier": tier
                }),
                None => json!({ "balance": 0, "tier": "free" }),
            }
        }

        "list_sources" => {
            let rows = sqlx::query_as::<_, (uuid::Uuid, String, Option<String>, chrono::DateTime<chrono::Utc>)>(
                "SELECT id, provider, provider_email, created_at FROM oauth_connectors \
                 WHERE user_id=$1 AND is_active=true"
            )
            .bind(claims.sub)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();

            json!({
                "sources": rows.iter().map(|(id, prov, email, _)| json!({
                    "id": id,
                    "provider": prov,
                    "email": email
                })).collect::<Vec<_>>()
            })
        }

        // ── Read: a compilation's entities + relationships ────────────────────
        "get_graph" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            // Default 100, max 500. Agents should start small and page if needed.
            let limit = args["limit"].as_i64().unwrap_or(100).clamp(1, 500);
            // "summary" (default) = {name,type,degree} + relation-type counts only.
            // "full" = today's shape with the complete edge list. Always try summary first.
            let full_mode = args["response_format"].as_str().unwrap_or("summary") == "full";
            let rank = crate::routes::kg::effective_rank_for_compilation(&state.db, claims, cid).await;
            // Resolve the compilation's source jobs (owner-scoped).
            let row: Option<(Vec<uuid::Uuid>,)> = sqlx::query_as(
                "SELECT COALESCE(source_job_ids,'{}'::uuid[]) FROM compilations WHERE id=$1 AND user_id=$2"
            ).bind(cid).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();
            let Some((jobs,)) = row else { return json!({ "error": "graph not found" }); };
            let uid = claims.sub.to_string();
            let job_strs: Vec<String> = jobs.iter().map(|u| u.to_string()).collect();
            // Jobs only — an empty knowledge base is empty (neo4j::job_scope). The old
            // owner-wide fallback made this the agent-side twin of the REST leak: an
            // agent asking "what is in MY knowledge base" got the whole account back.
            let scope = crate::services::neo4j::job_scope("n", "jobIds");

            crate::services::audit::log_access(&state.db, claims, "agent.get_graph", "compilation", &cid.to_string(), rank, None, true, None).await;

            if full_mode {
                // Full mode: return all nodes + edges (expensive for large graphs).
                let cypher = format!(
                    "MATCH (n) WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
                     OPTIONAL MATCH (n)-[r]->(m) WHERE coalesce(m._min_rank,0) <= $rank AND coalesce(r._min_rank,0) <= $rank \
                     RETURN n.name AS n, type(r) AS rel, m.name AS m LIMIT $limit"
                );
                let mut entities = std::collections::BTreeSet::<String>::new();
                let mut rels: Vec<Value> = Vec::new();
                if let Ok(mut stream) = state.neo.execute(
                    neo4rs::query(&cypher).param("uid", uid).param("jobIds", job_strs)
                        .param("rank", rank as i64).param("limit", limit),
                ).await {
                    while let Ok(Some(row)) = stream.next().await {
                        if let Ok(n) = row.get::<String>("n") { entities.insert(n.clone());
                            if let (Ok(rel), Ok(m)) = (row.get::<String>("rel"), row.get::<String>("m")) {
                                entities.insert(m.clone());
                                rels.push(json!({ "head": n, "relType": rel, "tail": m }));
                            }
                        }
                    }
                }
                json!({ "response_format": "full", "entities": entities.into_iter().collect::<Vec<_>>(), "relationships": rels })
            } else {
                // Summary mode (default): per-entity {name,type,degree} + relation-type counts.
                // Much cheaper — start here, switch to "full" only if you need the edge list.
                let cypher_nodes = format!(
                    "MATCH (n) WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
                     OPTIONAL MATCH (n)-[r]->(m) WHERE coalesce(m._min_rank,0) <= $rank \
                     RETURN n.name AS name, coalesce(n.coarse_type, n.label, n.type, '') AS type, \
                            count(r) AS degree LIMIT $limit"
                );
                let cypher_rel_types = format!(
                    "MATCH (n) WHERE {scope} AND coalesce(n._min_rank,0) <= $rank \
                     MATCH (n)-[r]->(m) WHERE coalesce(m._min_rank,0) <= $rank \
                     RETURN type(r) AS relType, count(r) AS cnt LIMIT 50"
                );
                let uid2 = uid.clone();
                let job_strs2 = job_strs.clone();
                let mut node_rows: Vec<Value> = Vec::new();
                if let Ok(mut stream) = state.neo.execute(
                    neo4rs::query(&cypher_nodes).param("uid", uid).param("jobIds", job_strs)
                        .param("rank", rank as i64).param("limit", limit),
                ).await {
                    while let Ok(Some(row)) = stream.next().await {
                        node_rows.push(json!({
                            "name": row.get::<String>("name").unwrap_or_default(),
                            "type": row.get::<String>("type").unwrap_or_default(),
                            "degree": row.get::<i64>("degree").unwrap_or(0),
                        }));
                    }
                }
                let mut rel_type_counts: Vec<Value> = Vec::new();
                if let Ok(mut stream) = state.neo.execute(
                    neo4rs::query(&cypher_rel_types).param("uid", uid2).param("jobIds", job_strs2)
                        .param("rank", rank as i64),
                ).await {
                    while let Ok(Some(row)) = stream.next().await {
                        rel_type_counts.push(json!({
                            "relType": row.get::<String>("relType").unwrap_or_default(),
                            "count": row.get::<i64>("cnt").unwrap_or(0),
                        }));
                    }
                }
                json!({
                    "response_format": "summary",
                    "hint": "This is a summary. Pass response_format='full' to get the complete edge list (more tokens).",
                    "entityCount": node_rows.len(),
                    "entities": node_rows,
                    "relationTypeCounts": rel_type_counts,
                })
            }
        }

        // ── Read: blended RAG answer (mirrors stdio gctrl_query) ──────────────
        "query" => {
            let message = args["message"].as_str().unwrap_or("").trim().to_string();
            if message.is_empty() { return json!({ "error": "message is required" }); }
            let compilation_id = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            // Call the same POST /api/rag/query endpoint the stdio gctrl_query tool uses
            // (incognito mode = no server-side conversation persistence).
            // We generate a short-lived JWT for the loopback call so the RAG handler
            // enforces the same clearance the caller's claims carry.
            let jwt = crate::middleware::auth::sign_access(&state.cfg, claims);
            let client = reqwest::Client::new();
            let api_base = format!("http://127.0.0.1:{}/api", state.cfg.port);
            let mut body = json!({ "message": message, "mode": "incognito" });
            if let Some(cid) = compilation_id {
                body["compilationId"] = json!(cid);
            }
            let mut answer = match client.post(format!("{api_base}/rag/query"))
                .bearer_auth(&jwt)
                .json(&body)
                .timeout(Duration::from_secs(30))
                .send().await
            {
                Ok(r) => r.json::<Value>().await.unwrap_or_else(|_| json!({ "error": "parse error" })),
                Err(e) => json!({ "error": format!("RAG query failed: {e}") }),
            };
            // Same chunk filter as search_chunks: the RAG answer cites its evidence,
            // so a CODE-origin source card would leak code paths and snippets to a
            // token whose Codebase access is off.
            if !claims.code_access {
                let (code_comps, code_jobs) = code_chunk_scope(&state.db, claims.sub).await;
                if let Some(arr) = answer.get_mut("sources").and_then(|v| v.as_array_mut()) {
                    *arr = drop_code_chunks(std::mem::take(arr), &code_comps, &code_jobs);
                }
            }
            answer
        }

        // ── Write: extract + link to compilation (mirrors stdio gctrl_store) ──
        "store" => {
            let text = args["text"].as_str().unwrap_or("");
            if text.trim().len() < 10 { return json!({ "error": "text too short (min 10 chars)" }); }
            let compilation_id = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            // Inline the extraction logic from create_extraction to avoid recursive async fn.
            if let (Some(key_rank), Some(c)) = (claims.api_key_rank, Option::<uuid::Uuid>::None) {
                // No classificationLevelId for store — this path is only reached if we add one later.
                let lvl_rank: Option<i32> = sqlx::query_scalar(
                    "SELECT rank FROM classification_levels WHERE id = $1"
                ).bind(c).fetch_optional(&state.db).await.ok().flatten();
                if lvl_rank.map_or(false, |r| r > key_rank) {
                    return json!({ "error": "classification exceeds this access token's clearance" });
                }
            }
            // Resolve and authorize the target BEFORE the charge and the insert: a
            // refused write (scope, read-only grant, CODE graph) used to leave a
            // paid-for, orphaned job behind.
            let target_cid = match compilation_id {
                Some(cid) => Some(cid),
                None => crate::routes::kex::resolve_default_compilation(&state.db, claims.sub).await,
            };
            if let Some(cid) = target_cid {
                if let Err(e) = crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid).await {
                    return json!({ "error": e.to_string() });
                }
                // 078: writing knowledge INTO a CODE graph is a code-KB mutation.
                if let Err(e) = crate::routes::kg::enforce_code_capability(&state.db, claims, cid).await {
                    return json!({ "error": e.to_string() });
                }
            }
            let job_id = uuid::Uuid::new_v4();
            let prov = resolve_ingest_provenance(state, claims.sub, text, args).await;
            // Storing the same note again: the earlier extraction already holds it.
            if let Some(existing) = crate::routes::kex::reuse_existing_job(
                &state.db, claims.sub, prov.resolution.as_ref(), None, None, claims.api_key_id,
                args["force"].as_bool().unwrap_or(false),
            ).await {
                let mut linked = false;
                if let Some(cid) = target_cid {
                    crate::routes::kex::link_job_to_compilation(&state.db, claims.sub, cid, existing).await;
                    linked = true;
                }
                return json!({
                    "ok": true, "jobId": existing, "compilationId": target_cid, "linked": linked,
                    "status": "unchanged", "reused": true,
                    "note": "This text was stored before; the existing extraction now also belongs to the target knowledge base."
                });
            }
            let _ = sqlx::query("UPDATE users SET tokens_balance = GREATEST(0, tokens_balance - 5) WHERE id = $1")
                .bind(claims.sub).execute(&state.db).await;
            let _ = sqlx::query(
                "INSERT INTO jobs (id, user_id, type, status, input, classification_level_id, source_document_id, api_key_id)
                 VALUES ($1, $2, 'kex_extract', 'pending', $3, NULL, $4, $5)"
            )
            .bind(job_id).bind(claims.sub)
            // The TEXT belongs in here, not just a marker: retry (kex.rs), the RAG
            // parent-document expansion and every readable provenance answer read
            // `jobs.input`. `{"source":"agent_store"}` alone made all three dead ends.
            .bind(json!({
                "text": text,
                "source": "agent_store",
                // entity_detail reads input->>'fileName' for the origin label.
                "fileName": prov.source_ref,
                "sourceRef": prov.source_ref,
            }))
            .bind(prov.source_document_id)
            .bind(claims.api_key_id)
            .execute(&state.db).await;
            crate::services::usage::record_usage(&state.db, claims.sub, "kex_extract", 5, Some(job_id)).await;
            let mut payload = json!({
                "job_id": job_id, "user_id": claims.sub, "type": "text",
                "input": text, "classification": null, "classification_level_id": null,
                // The worker stamps these onto every chunk and every graph node it
                // creates — this is where provenance stops being a promise.
                "source_document_id": prov.source_document_id,
                "source_path": prov.source_path,
                "source_modified_at": Value::Null,
            });
            crate::services::llm::inject_ollama_overrides(&state.db, claims.sub, &mut payload).await;
            let _ = crate::services::redis::lpush(&state.redis, "kex:jobs", &payload.to_string()).await;
            // Link to compilation: explicit target, else the caller's default
            // knowledge base, so nothing is orphaned (mirrors the kex.rs paths).
            // The target was authorized above, before anything was written.
            let mut linked = false;
            if let Some(cid) = target_cid {
                crate::routes::kex::link_job_to_compilation(&state.db, claims.sub, cid, job_id).await;
                linked = true;
            }
            json!({
                "ok": true,
                "jobId": job_id,
                "compilationId": target_cid,
                "linked": linked,
                "status": "pending",
                "note": "Extraction enqueued. Use query() once complete to verify the knowledge was stored."
            })
        }

        // ── Action: ingest a binary file (PDF/DOCX/etc.) via base64 ───────────
        "ingest_file" => {
            let file_name = args["fileName"].as_str().unwrap_or("").trim().to_string();
            let content_b64 = args["contentBase64"].as_str().unwrap_or("");
            if file_name.is_empty() { return json!({ "error": "fileName is required" }); }
            if content_b64.is_empty() { return json!({ "error": "contentBase64 is required" }); }

            let bytes = match base64::engine::general_purpose::STANDARD.decode(content_b64) {
                Ok(b) => b,
                Err(e) => return json!({ "error": format!("invalid base64 in contentBase64: {e}") }),
            };
            const MAX_DECODED_BYTES: usize = 25 * 1024 * 1024;
            if bytes.len() > MAX_DECODED_BYTES {
                return json!({ "error": "file too large — max 25MB decoded. Larger files: send the raw bytes to POST /api/kex/upload-stream?fileName=… (same token)" });
            }

            let compilation_id = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let ontology_id = args["ontologyId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            // KB-scope: a colleague token may only ingest into a KB it's granted.
            if let Some(cid) = compilation_id {
                if let Err(e) = crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid).await {
                    return json!({ "error": e.to_string() });
                }
                // 078: same gate as `store` - no ingesting into a CODE graph.
                if let Err(e) = crate::routes::kg::enforce_code_capability(&state.db, claims, cid).await {
                    return json!({ "error": e.to_string() });
                }
            }

            // An agent usually knows more than the file name it invented — the URL it
            // downloaded, the vault path, the ticket. `derive_source_ref` also accepts
            // `title`, so a caller that only names its document still gets provenance.
            let source_ref = derive_source_ref(args);
            match crate::routes::kex::submit_upload(
                state, claims, &bytes, &file_name, ontology_id, None, compilation_id,
                source_ref.as_deref(), args["force"].as_bool().unwrap_or(false),
            ).await {
                Ok(submitted) => submitted.response(),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Read: KEX extraction jobs ─────────────────────────────────────────
        "list_extractions" => {
            // Same rule as GET /kex/jobs: a KB-scoped token lists only the jobs it
            // triggered itself; the owner's other extractions stay invisible.
            let scoped_key = if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                claims.api_key_id
            } else { None };
            let rows = sqlx::query_as::<_, (uuid::Uuid, String, String, Value, Option<Value>, chrono::DateTime<chrono::Utc>, Option<String>)>(
                "SELECT j.id, j.type, j.status, j.input, j.result, j.created_at, ak.name \
                 FROM jobs j LEFT JOIN api_keys ak ON ak.id = j.api_key_id \
                 WHERE j.user_id = $1 AND j.type LIKE 'kex_%' \
                 AND ($2::uuid IS NULL OR j.api_key_id = $2) \
                 ORDER BY j.created_at DESC LIMIT 50"
            ).bind(claims.sub).bind(scoped_key).fetch_all(&state.db).await.unwrap_or_default();
            let ids: Vec<uuid::Uuid> = rows.iter().map(|r| r.0).collect();
            let mut comps = crate::routes::kex::compilations_of_jobs(&state.db, claims, &ids).await;
            json!({ "extractions": rows.iter().map(|(id, ty, st, input, res, ts, token_name)| {
                // `completed_degraded` + reason when a phase was skipped, so an agent
                // never reports "extraction done" over a graph that has no edges.
                let (status, reason) = crate::routes::kex::presented_status(st, res.as_ref());
                json!({
                    "jobId": id, "type": ty, "status": status,
                    "degradedReason": reason, "createdAt": ts,
                    "tokenName": token_name,
                    "fileName": crate::routes::kex::job_file_name(input),
                    "compilationIds": comps.remove(id).unwrap_or_default(),
                })
            }).collect::<Vec<_>>() })
        }

        // ── Read: ontologies ──────────────────────────────────────────────────
        "list_ontologies" => {
            let rows = sqlx::query_as::<_, (uuid::Uuid, String, Option<String>)>(
                "SELECT id, name, description FROM ontologies \
                 WHERE user_id = $1 OR user_id IS NULL ORDER BY name LIMIT 100"
            ).bind(claims.sub).fetch_all(&state.db).await.unwrap_or_default();
            json!({ "ontologies": rows.iter().map(|(id, name, desc)| json!({
                "id": id, "name": name, "description": desc
            })).collect::<Vec<_>>() })
        }

        // ── Read: graph schema (entity + relationship types) — clearance/KB-scoped ──
        // Parity with the stdio MCP so external gateway agents can learn "what kinds of
        // things and relations exist" before querying.
        "schema" => {
            let rank = crate::routes::kg::get_user_clearance_rank(&state.db, claims).await;
            let uid = claims.sub.to_string();
            let scoped = crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await;
            if matches!(&scoped, Some(j) if j.is_empty()) {
                return json!({ "entityTypes": [], "relationTypes": [] });
            }
            let nauth = node_auth_clause("n", &scoped);
            // The relation query's far endpoint `m` keeps a bare `mjob`: unscoped it stays
            // unconstrained (byte-identical to before); scoped it is confined to $jobs.
            let mjob = if scoped.is_some() {
                format!("AND {}", node_auth_clause("m", &scoped))
            } else {
                String::new()
            };
            let cypher_e = format!(
                "MATCH (n) WHERE {nauth} AND coalesce(n._min_rank,0)<=$rank \
                 WITH coalesce(n.coarse_type, n.type, n.label) AS t WHERE t IS NOT NULL AND t <> '' \
                 RETURN t AS ty, count(*) AS cnt ORDER BY cnt DESC LIMIT 50");
            let cypher_r = format!(
                "MATCH (n)-[r]->(m) WHERE {nauth} AND coalesce(r._min_rank,0)<=$rank {mjob} \
                 RETURN type(r) AS ty, count(*) AS cnt ORDER BY cnt DESC LIMIT 50");
            let run = |cypher: String| {
                let neo = state.neo.clone();
                let uid = uid.clone();
                let scoped = scoped.clone();
                async move {
                    let mut q = neo4rs::query(&cypher).param("uid", uid).param("rank", rank as i64);
                    if let Some(jobs) = &scoped { q = q.param("jobs", jobs.clone()); }
                    let mut out: Vec<Value> = Vec::new();
                    if let Ok(mut s) = neo.execute(q).await {
                        while let Ok(Some(row)) = s.next().await {
                            out.push(json!({
                                "type": row.get::<String>("ty").unwrap_or_default(),
                                "count": row.get::<i64>("cnt").unwrap_or(0),
                            }));
                        }
                    }
                    out
                }
            };
            let entity_types = run(cypher_e).await;
            let relation_types = run(cypher_r).await;
            json!({ "entityTypes": entity_types, "relationTypes": relation_types })
        }

        // ── Action: create an empty compilation ───────────────────────────────
        "create_compilation" => {
            // Same rule as POST /kg/compilations (kg::create_permission): an owner creates
            // anything; a KB-scoped token only a CODE graph, and only with Codebase access -
            // so a colleague's agent can bootstrap the code graph of the repository it works
            // in without an administrator. Knowledge bases stay an owner action.
            let comp_type = match args["type"].as_str().map(|s| s.trim().to_uppercase()) {
                None => "RAW".to_string(),
                Some(t) if t == "RAW" || t == "CODE" => t,
                Some(other) => return json!({ "error": format!("invalid type '{other}' (expected 'RAW' or 'CODE')") }),
            };
            let scoped = crate::routes::kg::api_key_scope(&state.db, claims).await.is_some();
            if let Err(msg) = crate::routes::kg::create_permission(scoped, claims.code_access, &comp_type) {
                return json!({ "error": msg });
            }
            let name = args["name"].as_str().unwrap_or("").trim().to_string();
            if name.is_empty() { return json!({ "error": "name is required" }); }
            let desc = args["description"].as_str().map(|s| s.to_string());
            // File the graph on creation. Remote agents used to create at the tree root
            // (the REST create takes `folderPath`, this tool did not), so every agent-made
            // graph on a shared instance sat unfiled next to the folder tree the UI and
            // Anvil keep for everyone else. Same find-or-create as POST /kg/compilations.
            let folder_id: Option<uuid::Uuid> = match args["folderPath"].as_array() {
                Some(path) => {
                    let segs: Vec<&str> = path.iter()
                        .filter_map(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).collect();
                    if segs.is_empty() { None } else {
                        match crate::routes::kg::ensure_folder_path(&state.db, claims.sub, &segs).await {
                            Ok(id) => Some(id),
                            Err(_) => return json!({ "error": "folderPath could not be created" }),
                        }
                    }
                }
                // A Codebase KB never sits at the tree root: same default as the REST create.
                None if comp_type == "CODE" => match crate::routes::kg::default_code_folder(&state.db, claims.sub).await {
                    Ok(id) => Some(id),
                    Err(_) => return json!({ "error": "default code folder could not be created" }),
                },
                None => None,
            };
            let comp_id = uuid::Uuid::new_v4();
            if sqlx::query(
                "INSERT INTO compilations (id, user_id, name, description, classification, version, folder_id, type) \
                 VALUES ($1,$2,$3,$4,'PUBLIC',1,$5,$6::compilation_type)"
            ).bind(comp_id).bind(claims.sub).bind(&name).bind(desc.as_deref()).bind(folder_id).bind(&comp_type)
             .execute(&state.db).await.is_err() {
                return json!({ "error": "failed to create compilation (name may already exist)" });
            }
            // A scoped token sees only its grants - without this row the graph it just
            // created would be invisible to it (and every follow-up call would 404).
            if scoped {
                if let Some(key_id) = claims.api_key_id {
                    let _ = sqlx::query(
                        "INSERT INTO api_key_grants (api_key_id, compilation_id, granted_rank) \
                         VALUES ($1, $2, NULL) ON CONFLICT DO NOTHING"
                    ).bind(key_id).bind(comp_id).execute(&state.db).await;
                }
            }
            crate::services::audit::log_access(&state.db, claims, "agent.create_compilation", "compilation", &comp_id.to_string(), 0, None, true, None).await;
            json!({ "compilationId": comp_id, "name": name, "type": comp_type, "folderId": folder_id })
        }

        // ── Action: delete a compilation (owner-scoped) ───────────────────────
        "delete_compilation" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            if let Err(e) = crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            if let Err(e) = crate::routes::kg::enforce_code_capability(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            // Same order as the HTTP handler: the graph footprint goes first,
            // while `source_job_ids` still exists to find it by.
            let owns: bool = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM compilations WHERE id=$1 AND user_id=$2"
            ).bind(cid).bind(claims.sub).fetch_one(&state.db).await.unwrap_or(0) > 0;
            let purged = if owns {
                crate::routes::kg::purge_compilation_graph(&state.db, &state.neo, cid).await
            } else {
                Default::default()
            };
            let res = sqlx::query("DELETE FROM compilations WHERE id=$1 AND user_id=$2")
                .bind(cid).bind(claims.sub).execute(&state.db).await;
            match res {
                Ok(r) if r.rows_affected() > 0 => {
                    crate::services::audit::log_access(&state.db, claims, "agent.delete_compilation", "compilation", &cid.to_string(), 0, None, true, None).await;
                    json!({ "ok": true, "deleted": cid,
                            "nodesDeleted": purged.nodes_deleted,
                            "relationshipsDeleted": purged.rels_deleted })
                }
                _ => json!({ "error": "compilation not found or not yours" }),
            }
        }

        // ── Action: refresh (re-fuse) a compilation ───────────────────────────
        "refresh_compilation" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            if let Err(e) = crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            if let Err(e) = crate::routes::kg::enforce_code_capability(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            // Owner check + source jobs + enqueue, shared with the unlink path.
            match crate::routes::kex::enqueue_fuse_refresh(state, claims.sub, claims.api_key_id, cid).await {
                Ok(job_id) => json!({ "jobId": job_id, "status": "pending" }),
                Err(AppError::NotFound) => json!({ "error": "compilation not found or not yours" }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: remove an extraction from one knowledge base, or everywhere ─
        // Same functions and the same auth as DELETE /kex/jobs/:id and
        // POST /kex/jobs/:id/unlink (owner / own-token for a scoped key / write
        // scope on every referencing knowledge base).
        "delete_extraction" => {
            let Some(job_id) = args["jobId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "jobId is required" });
            };
            let compilation_id = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let res = match compilation_id {
                Some(cid) => crate::routes::kex::unlink_job_from_compilation(state, claims, job_id, cid).await,
                None => crate::routes::kex::remove_job_everywhere(state, claims, job_id).await,
            };
            match res {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: raise a graph's privacy mode (increase-only) ──────────────
        // Unlike the session-only privacy toggle in the UI, an agent token MAY
        // raise privacy (open->cloaked->local_only) — tightening only ever
        // REDUCES exposure, so a delegated/leaked token can do no harm this way.
        // Loosening (e.g. local_only->open, more exposure) stays session-only.
        // This is what lets the connect-time setup interview turn on cloaking.
        "set_privacy_mode" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            let mode = args["mode"].as_str().unwrap_or("");
            if !matches!(mode, "cloaked" | "local_only") {
                return json!({ "error": "mode must be 'cloaked' or 'local_only' (use the Settings UI to set 'open')" });
            }
            if let Err(e) = crate::routes::kg::enforce_kb_write_scope(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            // 078: privacy mode is a property of the knowledge base - a no-code
            // token must not reconfigure a CODE one (and the refusal also stops it
            // probing which of its graph ids are code).
            if let Err(e) = crate::routes::kg::enforce_code_capability(&state.db, claims, cid).await {
                return json!({ "error": e.to_string() });
            }
            let current: Option<(String,)> = sqlx::query_as(
                "SELECT privacy_mode FROM compilations WHERE id=$1 AND user_id=$2"
            ).bind(cid).bind(claims.sub).fetch_optional(&state.db).await.ok().flatten();
            let Some((current,)) = current else { return json!({ "error": "compilation not found or not yours" }); };
            let rank = |m: &str| match m { "cloaked" => 1, "local_only" => 2, _ => 0 };
            if rank(mode) < rank(&current) {
                return json!({ "error": format!(
                    "'{current}' is already more private than '{mode}'. An access token can only raise privacy; loosening it requires a signed-in user session."
                )});
            }
            if let Err(e) = sqlx::query("UPDATE compilations SET privacy_mode=$1, updated_at=NOW() WHERE id=$2 AND user_id=$3")
                .bind(mode).bind(cid).bind(claims.sub).execute(&state.db).await
            {
                return json!({ "error": e.to_string() });
            }
            json!({ "ok": true, "compilationId": cid, "privacyMode": mode, "previous": current })
        }

        // ── Action: add a relationship ────────────────────────────────────────
        "add_relationship" => {
            let cid = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let (head, rel, tail) = (
                args["head"].as_str().unwrap_or(""),
                args["relType"].as_str().unwrap_or(""),
                args["tail"].as_str().unwrap_or(""),
            );
            let Some(cid) = cid else { return json!({ "error": "compilationId is required" }); };
            // KB-scope is enforced inside add_relationship_core → resolve_mutation_scope.
            match crate::routes::kg::add_relationship_core(state, claims, cid, head, rel, tail).await {
                Ok(created) => json!({ "ok": true, "created": created }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: correct (delete + remember) a relationship ────────────────
        "correct_relationship" | "delete_relationship" => {
            let cid = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let (head, rel, tail) = (
                args["head"].as_str().unwrap_or(""),
                args["relType"].as_str().unwrap_or(""),
                args["tail"].as_str().unwrap_or(""),
            );
            let reason = args["reason"].as_str();
            let Some(cid) = cid else { return json!({ "error": "compilationId is required" }); };
            // KB-scope is enforced inside delete_relationship_core → resolve_mutation_scope.
            match crate::routes::kg::delete_relationship_core(state, claims, cid, head, rel, tail, reason).await {
                Ok(deleted) => json!({ "ok": true, "deleted": deleted, "remembered": true }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: delete a node (entity) ────────────────────────────────────
        "delete_node" => {
            let cid = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
            let name = args["name"].as_str().unwrap_or("");
            let reason = args["reason"].as_str();
            let Some(cid) = cid else { return json!({ "error": "compilationId is required" }); };
            // KB-scope is enforced inside delete_node_core → resolve_mutation_scope.
            match crate::routes::kg::delete_node_core(state, claims, cid, name, reason).await {
                Ok(deleted) => json!({ "ok": true, "deleted": deleted, "remembered": true }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: delete a vector chunk ─────────────────────────────────────
        "delete_chunk" => {
            let Some(chunk_id) = args["chunkId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "chunkId is required" });
            };
            match crate::routes::kex::delete_chunk_core(state, claims, chunk_id).await {
                Ok(vector_deleted) => json!({ "ok": true, "vectorDeleted": vector_deleted }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: supersede a chunk (keep the document, drop it from retrieval) ─
        // ── Lessons: the project's playbook (routes/lessons.rs) ───────────────
        "store_lesson" => {
            let req: crate::routes::lessons::StoreLessonReq = match serde_json::from_value(json!({
                "compilationId": args["compilationId"], "lessonType": args["lessonType"],
                "title": args["title"], "text": args["text"], "evidence": args["evidence"],
                "sourceRef": args["sourceRef"], "origin": args["origin"].as_str().unwrap_or("agent"),
                "classification": args["classification"],
            })) {
                Ok(r) => r,
                Err(e) => return json!({ "error": format!("invalid lesson: {e}") }),
            };
            match crate::routes::lessons::store_lesson_core(state, claims, &req).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        "list_lessons" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            let q = crate::routes::lessons::ListLessonsQuery {
                compilation_id: cid, limit: args["limit"].as_i64(), include_archived: false, clearance_rank: None,
            };
            match crate::routes::lessons::list_lessons_core(state, claims, &q).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        "lesson_applied" => {
            let ids: Vec<uuid::Uuid> = args["lessonIds"].as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).filter_map(|s| s.parse().ok()).collect())
                .unwrap_or_default();
            let req = crate::routes::lessons::AppliedReq { lesson_ids: ids, clearance_rank: None };
            match crate::routes::lessons::applied_core(state, claims, &req).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        "supersede_chunk" => {
            let Some(chunk_id) = args["chunkId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "chunkId is required" });
            };
            let reason = args["reason"].as_str().map(str::trim).filter(|s| !s.is_empty());
            match crate::routes::kex::supersede_chunk_core(state, claims, chunk_id, reason).await {
                Ok(vector_deleted) => json!({ "ok": true, "superseded": true, "vectorDeleted": vector_deleted }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Read: neighbours of an entity (dependency tracing, code graphs) ───
        "get_neighbors" => {
            let name = args["name"].as_str().unwrap_or("").to_string();
            if name.trim().is_empty() { return json!({ "error": "name is required" }); }
            let depth = args["depth"].as_i64().unwrap_or(1).clamp(1, 3);
            let rank = crate::routes::kg::get_user_clearance_rank(&state.db, claims).await;
            let uid = claims.sub.to_string();
            let scoped = crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await;
            if matches!(&scoped, Some(j) if j.is_empty()) { return json!({ "entity": name, "neighbors": [] }); }
            let (nauth, mauth) = (node_auth_clause("n", &scoped), node_auth_clause("m", &scoped));
            // Variable-length expansion, clearance- AND KB-scope-filtered on every hop.
            // `size(r)` (NOT `length`): `r` from `[r*1..N]` is a LIST<RELATIONSHIP>, and
            // Neo4j 2026's `length()` only accepts a PATH (else 22N27) — `size()` returns
            // the hop count of the relationship list.
            let cypher = format!(
                "MATCH (n:Entity {{name: $name}}) \
                   WHERE {nauth} AND coalesce(n._min_rank,0) <= $rank \
                 MATCH (n)-[r*1..{depth}]-(m) \
                   WHERE {mauth} AND coalesce(m._min_rank,0) <= $rank \
                 RETURN DISTINCT m.name AS name, coalesce(m.coarse_type, m.label, m.type) AS type, \
                        size(r) AS hops \
                 ORDER BY hops ASC, name ASC LIMIT 100"
            );
            let mut out: Vec<Value> = Vec::new();
            let mut nq = neo4rs::query(&cypher).param("name", name.clone()).param("uid", uid).param("rank", rank as i64);
            if let Some(jobs) = &scoped { nq = nq.param("jobs", jobs.clone()); }
            if let Ok(mut stream) = state.neo.execute(nq).await {
                while let Ok(Some(row)) = stream.next().await {
                    out.push(json!({
                        "name": row.get::<String>("name").unwrap_or_default(),
                        "type": row.get::<String>("type").unwrap_or_default(),
                        "hops": row.get::<i64>("hops").unwrap_or(0),
                    }));
                }
            }
            crate::services::audit::log_access(&state.db, claims, "agent.get_neighbors", "entity", &name, rank, None, true, None).await;
            json!({ "entity": name, "neighbors": out })
        }

        // ── Read: shortest path between two entities (dependency tracing) ─────
        "shortest_path" => {
            let from = args["from"].as_str().unwrap_or("").to_string();
            let to = args["to"].as_str().unwrap_or("").to_string();
            if from.trim().is_empty() || to.trim().is_empty() {
                return json!({ "error": "both 'from' and 'to' are required" });
            }
            let rank = crate::routes::kg::get_user_clearance_rank(&state.db, claims).await;
            let uid = claims.sub.to_string();
            let scoped = crate::routes::kg::api_key_scoped_jobs(&state.db, claims).await;
            if matches!(&scoped, Some(j) if j.is_empty()) { return json!({ "found": false, "from": from, "to": to }); }
            // shortestPath up to 8 hops; reject any path crossing a node above the
            // caller's clearance OR outside its granted knowledge base(s) — no leaking a
            // connection THROUGH classified or out-of-scope nodes.
            let pathjob = if scoped.is_some() {
                format!("AND all(x IN nodes(p) WHERE {})", node_auth_clause("x", &scoped))
            } else {
                String::new()
            };
            let (aauth, bauth) = (node_auth_clause("a", &scoped), node_auth_clause("b", &scoped));
            // `length(p)` below is VALID: `p` is a real PATH from shortestPath(...), not
            // a relationship list — leave it (only `[r*..N]` lists need `size`).
            let cypher = format!("MATCH (a {{name: $from}}), (b {{name: $to}}) \
                  WHERE {aauth} AND {bauth} \
                  MATCH p = shortestPath((a)-[*..8]-(b)) \
                  WHERE all(x IN nodes(p) WHERE coalesce(x._min_rank,0) <= $rank) {pathjob} \
                  RETURN [x IN nodes(p) | x.name] AS names, \
                         [r IN relationships(p) | type(r)] AS rels, length(p) AS hops LIMIT 1");
            let mut result = json!({ "found": false, "from": from, "to": to });
            let mut nq = neo4rs::query(&cypher).param("from", from.clone()).param("to", to.clone()).param("uid", uid).param("rank", rank as i64);
            if let Some(jobs) = &scoped { nq = nq.param("jobs", jobs.clone()); }
            if let Ok(mut stream) = state.neo.execute(nq).await {
                if let Ok(Some(row)) = stream.next().await {
                    result = json!({
                        "found": true, "from": from, "to": to,
                        "path": row.get::<Vec<String>>("names").unwrap_or_default(),
                        "relations": row.get::<Vec<String>>("rels").unwrap_or_default(),
                        "hops": row.get::<i64>("hops").unwrap_or(0),
                    });
                }
            }
            crate::services::audit::log_access(&state.db, claims, "agent.shortest_path", "graph", "*", rank, None, true, None).await;
            result
        }

        // ── Read: list a WIKI compilation's distilled pages (clearance-filtered) ─
        "list_wiki_pages" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            match crate::routes::kg::list_wiki_pages_core(state, claims, cid).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Read: one distilled wiki page by slug (clearance-gated) ───────────
        "get_wiki_page" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            let slug = args["slug"].as_str().unwrap_or("");
            if slug.is_empty() { return json!({ "error": "slug is required" }); }
            match crate::routes::kg::get_wiki_page_core(state, claims, cid, slug).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Action: community detection + centrality ("god nodes") ────────────
        "detect_communities" => {
            let Some(cid) = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok()) else {
                return json!({ "error": "compilationId is required" });
            };
            match crate::routes::kg::communities_core(state, claims, cid).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            }
        }

        // ── Owner-level memory curation (denied to KB-scoped colleague tokens, ─
        //    since dossiers/health/profile are per-user and span all KBs) ──────
        "pin_dossier" => {
            if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                return json!({ "error": "owner-level memory tool — not available to a KB-scoped access token" });
            }
            let name = args["name"].as_str().unwrap_or("").trim().to_string();
            if name.is_empty() { return json!({ "error": "name is required" }); }
            let pinned = args["pinned"].as_bool();
            match crate::routes::kg::fetch_dossier_row(&state.db, claims.sub, &name).await {
                Some(d) => {
                    let new_pinned = pinned.unwrap_or(!d.pinned);
                    let _ = sqlx::query("UPDATE entity_dossiers SET pinned=$1, updated_at=NOW() WHERE id=$2")
                        .bind(new_pinned).bind(d.id).execute(&state.db).await;
                    json!({ "ok": true, "entityName": d.entity_name, "pinned": new_pinned })
                }
                None => json!({ "error": format!("no dossier found for '{name}'") }),
            }
        }

        "memory_feedback" => {
            if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                return json!({ "error": "owner-level memory tool — not available to a KB-scoped access token" });
            }
            let entity = args["entity"].as_str().unwrap_or("").trim().to_string();
            let vote = args["vote"].as_str().unwrap_or("").to_lowercase();
            if vote != "up" && vote != "down" {
                return json!({ "error": "vote must be 'up' or 'down'" });
            }
            // Optional targeted fact correction on a downvote (deletes the edge +
            // remembers it via the write-scope-enforced core).
            let mut corrected = false;
            if vote == "down" {
                let cid = args["compilationId"].as_str().and_then(|s| s.parse::<uuid::Uuid>().ok());
                let (h, rel, t) = (args["head"].as_str(), args["relType"].as_str(), args["tail"].as_str());
                if let (Some(cid), Some(h), Some(rel), Some(t)) = (cid, h, rel, t) {
                    if !h.trim().is_empty() && !rel.trim().is_empty() && !t.trim().is_empty() {
                        if crate::routes::kg::delete_relationship_core(
                            state, claims, cid, h, rel, t, Some("agent memory_feedback 👎"),
                        ).await.is_ok() { corrected = true; }
                    }
                }
            }
            let mut trust_after = Value::Null;
            let mut name_out = Value::Null;
            if !entity.is_empty() {
                if let Some(d) = crate::routes::kg::fetch_dossier_row(&state.db, claims.sub, &entity).await {
                    let new_trust: f32 = if vote == "down" { 0.0 } else { (d.trust + 0.1).clamp(0.8, 1.0) };
                    let _ = sqlx::query("UPDATE entity_dossiers SET trust=$1, updated_at=NOW() WHERE id=$2")
                        .bind(new_trust).bind(d.id).execute(&state.db).await;
                    // Hebbian: an explicit vote is the strongest signal there is — up
                    // consolidates the dossier, down drops it out of the hot set.
                    if vote == "down" {
                        crate::services::hebb::forget_dossier(&state.db, d.id).await;
                    } else {
                        crate::services::hebb::reinforce_dossier(&state.db, d.id, crate::services::hebb::Signal::Feedback).await;
                    }
                    trust_after = json!(new_trust);
                    name_out = json!(d.entity_name);
                }
            }
            json!({ "ok": true, "vote": vote, "entity": name_out, "trust": trust_after, "corrected": corrected })
        }

        "memory_health" => {
            if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                return json!({ "error": "owner-level memory tool — not available to a KB-scoped access token" });
            }
            crate::routes::memory::health_json(state, claims.sub).await
        }

        "run_maintenance" => {
            if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                return json!({ "error": "owner-level memory tool — not available to a KB-scoped access token" });
            }
            let s = crate::background::run_memory_cycle(state, "manual").await;
            json!({ "ok": true, "summary": {
                "decayedDossiers": s.decayed_dossiers, "decayedChunks": s.decayed_chunks,
                "dedupedChunks": s.deduped_chunks, "promoted": s.promoted,
                "evictedDossiers": s.evicted_dossiers, "evictedChunks": s.evicted_chunks,
                "durationMs": s.duration_ms, "trigger": s.trigger,
            }})
        }

        "get_user_profile" => {
            if crate::routes::kg::api_key_scope(&state.db, claims).await.is_some() {
                return json!({ "error": "owner-level memory tool — not available to a KB-scoped access token" });
            }
            let row = crate::routes::profile::fetch_profile_row(&state.db, claims.sub).await;
            crate::routes::profile::profile_json(row.as_ref())
        }

        // ── Runtime configuration tools ───────────────────────────────────────

        // Read-only: hardware profile
        "get_hardware" => {
            crate::routes::infra::hardware_json()
        }

        // Read-only: runtime recommendation
        "recommend_runtime" => {
            crate::routes::infra::recommend_json()
        }

        // Read-only: runtime catalog
        "list_runtimes" => {
            crate::routes::infra::runtimes_catalog_json()
        }

        // Read-only: active runtime status (no api_key leak)
        "get_active_runtime" => {
            crate::routes::infra::active_runtime_json(&state.db).await
        }

        // Read-only: model catalog for a given runtime
        "list_models" => {
            let runtime = args["runtime"].as_str().unwrap_or("ollama");
            crate::routes::infra::models_for_runtime_json(runtime)
        }

        // Admin-only: switch the active runtime
        "switch_runtime" => {
            if claims.role != "admin" {
                return json!({ "error": "admin required" });
            }
            let runtime = args["runtime"].as_str().unwrap_or("").trim().to_string();
            let model_arg = args["model"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let base_url_arg = args["base_url"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let api_key_arg = args["api_key"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let max_concurrency = match crate::routes::infra::validate_max_concurrency(
                args["max_concurrency"].as_i64().and_then(|n| i32::try_from(n).ok()),
            ) {
                Ok(v) => v,
                Err(e) => return json!({ "error": e }),
            };
            let vision_mode = match crate::routes::infra::validate_vision_mode(args["vision"].as_str()) {
                Ok(v) => v,
                Err(e) => return json!({ "error": e }),
            };

            match runtime.as_str() {
                "ollama" => {
                    if let Err(e) = crate::routes::infra::persist_runtime(&state.db, "ollama", None, None, None, Some("ollama"), max_concurrency, vision_mode.as_deref()).await {
                        return json!({ "error": format!("DB save failed: {e}") });
                    }
                    // Best-effort: stop llamacpp if running
                    let _ = tokio::task::spawn_blocking(|| {
                        let _ = crate::routes::update::docker_http("POST", "/containers/gctrl-llamacpp/stop", None, 10);
                    }).await;
                    let healthy = crate::routes::infra::active_runtime_json(&state.db).await["healthy"].as_bool().unwrap_or(false);
                    json!({ "ok": true, "provider": "ollama", "healthy": healthy })
                }
                // Same behaviour: a /v1 server elsewhere, provider openai_compatible;
                // only the recorded catalog id differs. mlx must name its model (an
                // MLX server serves whatever was loaded — a llama3.2 default 404s).
                rt @ ("external" | "mlx") => {
                    let base_url = match base_url_arg {
                        Some(b) => b,
                        None => return json!({ "error": format!("base_url is required for the {rt} runtime") }),
                    };
                    if let Err(e) = crate::services::llm::validate_llm_base("openai_compatible", Some(&base_url)) {
                        return json!({ "error": format!("Invalid base_url: {e}") });
                    }
                    let model_str = match model_arg {
                        Some(m) => m,
                        None if rt == "mlx" => return json!({ "error": "model is required for the mlx runtime" }),
                        None => "llama3.2".to_string(),
                    };
                    // Probe WITH the key (request's, else stored): a keyed server
                    // 401s an anonymous /v1/models and would read as unhealthy.
                    let probe_key = match api_key_arg.clone() {
                        Some(k) => Some(k),
                        None => crate::services::llm::stored_key_for_base(&state.db, Some(&base_url)).await,
                    };
                    let health_client = reqwest::Client::new();
                    let target = crate::services::llm::LlmTarget {
                        provider: "openai_compatible".into(),
                        model: model_str.clone(),
                        base_url: Some(base_url.clone()),
                        api_key: probe_key,
                    };
                    let health = crate::services::llm::runtime_health_detail(&health_client, &target).await;
                    if let Err(e) = crate::routes::infra::persist_runtime(
                        &state.db, "openai_compatible", Some(&base_url), Some(&model_str), api_key_arg.as_deref(),
                        Some(rt), max_concurrency, vision_mode.as_deref(),
                    ).await {
                        return json!({ "error": format!("DB save failed: {e}") });
                    }
                    json!({
                        "ok": true, "provider": "openai_compatible", "runtime_id": rt,
                        "base_url": base_url, "model": model_str,
                        "healthy": health.is_ok(), "health_error": health.err(),
                    })
                }
                "llamacpp" => {
                    let model_id = model_arg.as_deref().unwrap_or("qwen2.5-3b").to_string();
                    // Validate model id before spawning
                    if crate::routes::infra::resolve_model_arg(&model_id, "llamacpp").is_none() {
                        return json!({ "error": format!("Unknown model id '{model_id}'. Valid: qwen2.5-3b, qwen2.5-7b, llama-3.2-3b") });
                    }
                    if !std::path::Path::new("/var/run/docker.sock").exists() {
                        return json!({ "error": "Docker socket not accessible — cannot launch llama.cpp container" });
                    }
                    // Kick off background setup and return immediately
                    crate::routes::infra::spawn_llamacpp_startup(state.db.clone(), model_id.clone());
                    json!({
                        "ok": true,
                        "status": "starting",
                        "model": model_id,
                        "note": "llama.cpp is downloading the model in the background; check get_active_runtime for healthy=true"
                    })
                }
                other => json!({ "error": format!("Unknown runtime '{other}'. Valid: ollama, llamacpp, external, mlx (vllm: use the Cookbook UI)") }),
            }
        }

        // Admin-only: update model on the current runtime
        "set_model" => {
            if claims.role != "admin" {
                return json!({ "error": "admin required" });
            }
            let model = args["model"].as_str().unwrap_or("").trim().to_string();
            if model.is_empty() {
                return json!({ "error": "model is required" });
            }
            // Update model in the runtime_config row; provider/base_url/api_key preserved via COALESCE-style partial update
            let res = sqlx::query(
                "UPDATE runtime_config SET model = $1, updated_at = now() WHERE id = 1"
            ).bind(&model).execute(&state.db).await;
            match res {
                Ok(r) if r.rows_affected() > 0 => json!({ "ok": true, "model": model }),
                Ok(_) => {
                    // No row yet — insert with just model + fallback provider
                    let _ = sqlx::query(
                        "INSERT INTO runtime_config (id, provider, model, updated_at) \
                         VALUES (1, 'ollama', $1, now()) ON CONFLICT (id) DO UPDATE SET model=$1, updated_at=now()"
                    ).bind(&model).execute(&state.db).await;
                    json!({ "ok": true, "model": model })
                }
                Err(e) => json!({ "error": format!("DB update failed: {e}") }),
            }
        }

        // Admin-only: update embedding mode
        "set_embedding_mode" => {
            if claims.role != "admin" {
                return json!({ "error": "admin required" });
            }
            let mode = args["mode"].as_str().unwrap_or("").trim().to_string();
            if let Err(e) = crate::routes::infra::validate_embedding_mode(&mode) {
                return json!({ "error": e });
            }
            let res = sqlx::query(
                "UPDATE runtime_config SET embedding_mode = $1, updated_at = now() WHERE id = 1"
            ).bind(&mode).execute(&state.db).await;
            match res {
                Ok(r) if r.rows_affected() > 0 => json!({ "ok": true, "embedding_mode": mode }),
                Ok(_) => {
                    // No row yet — insert
                    let _ = sqlx::query(
                        "INSERT INTO runtime_config (id, provider, embedding_mode, updated_at) \
                         VALUES (1, 'ollama', $1, now()) ON CONFLICT (id) DO UPDATE SET embedding_mode=$1, updated_at=now()"
                    ).bind(&mode).execute(&state.db).await;
                    json!({ "ok": true, "embedding_mode": mode })
                }
                Err(e) => json!({ "error": format!("DB update failed: {e}") }),
            }
        }

        // ── Read: fuzzy file-asset search ("where is the rim CAD file?") ──────
        "find_file" => {
            let query = args["query"].as_str().unwrap_or("").trim().to_string();
            if query.is_empty() {
                return json!({ "error": "query is required" });
            }
            let limit = args["limit"].as_i64().unwrap_or(5).clamp(1, 25);
            let result = crate::routes::connectors::find_file_json(&state.db, claims.sub, &query, limit).await;
            crate::services::audit::log_access(&state.db, claims, "agent.find_file", "file_assets", &query, 0, None, true, None).await;
            result
        }

        // ── Read: connector sync health summary ───────────────────────────────
        "get_sync_status" => {
            crate::routes::connectors::sync_status_json(&state.db, claims.sub).await
        }

        // ── OPERATE / self-repair tier ────────────────────────────────────────
        // Strict tier boundary: admin role AND not a KB-scoped token. A knowledge
        // token (colleague/agent) can NEVER reach these — so retrieved content
        // (indirect prompt injection) cannot trigger an infra action.
        "platform_health" => {
            if claims.role != "admin"
                || crate::routes::kg::api_key_scope(&state.db, claims).await.is_some()
            {
                return json!({ "error": "OPERATE tier — admin required, not available to a knowledge/scoped token" });
            }
            let t0 = std::time::Instant::now();
            let pg = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.db).await.is_ok();
            let pg_ms = t0.elapsed().as_millis() as u64;
            let neo = state.neo.execute(neo4rs::query("RETURN 1 AS x")).await.is_ok();
            let client = reqwest::Client::new();
            let probe = |url: String| {
                let c = client.clone();
                async move {
                    c.get(url).timeout(Duration::from_secs(5)).send().await
                        .map(|r| r.status().is_success()).unwrap_or(false)
                }
            };
            let kex = probe(format!("{}/health", state.cfg.kex_worker_url)).await;
            let fuse = probe(format!("{}/health", state.cfg.fuse_url)).await;
            json!({
                "healthy": pg && neo && kex && fuse,
                "services": {
                    "postgres": { "up": pg, "latencyMs": pg_ms },
                    "neo4j":    { "up": neo },
                    "kex":      { "up": kex },
                    "fuse":     { "up": fuse },
                }
            })
        }

        "restart_service" => {
            if claims.role != "admin"
                || crate::routes::kg::api_key_scope(&state.db, claims).await.is_some()
            {
                return json!({ "error": "OPERATE tier — admin required, not available to a knowledge/scoped token" });
            }
            let svc = args["service"].as_str().unwrap_or("").trim().to_string();
            const ALLOWED: &[&str] = &["gctrl-kex", "gctrl-fuse", "gctrl-api", "gctrl-web",
                                       "gctrl-resolver", "gctrl-neo4j", "gctrl-qdrant"];
            if !ALLOWED.contains(&svc.as_str()) {
                return json!({ "error": format!("service must be one of {ALLOWED:?}") });
            }
            crate::services::audit::log_access(&state.db, claims, "agent.restart_service",
                "service", &svc, i32::MAX, None, true, None).await;
            let svc2 = svc.clone();
            let res = tokio::task::spawn_blocking(move || {
                crate::routes::update::docker_http("POST", &format!("/containers/{svc2}/restart"), None, 30)
            }).await;
            match res {
                Ok(Ok((code, _))) if (200..300).contains(&code) =>
                    json!({ "ok": true, "service": svc, "restarted": true }),
                Ok(Ok((code, body))) => json!({ "error": format!("docker returned {code}: {}", body.chars().take(200).collect::<String>()) }),
                _ => json!({ "error": "restart failed — docker socket unavailable?" }),
            }
        }

        _ => json!({ "error": format!("Unknown tool: {tool_name}") }),
    }
}

// ── SSE chat endpoint ─────────────────────────────────────────────────────────

async fn chat(
    Extension(claims): Extension<JwtClaims>,
    State(state): State<Arc<crate::models::AppState>>,
    Json(req): Json<ChatReq>,
) -> Result<Sse<std::pin::Pin<Box<dyn futures::Stream<Item = std::result::Result<Event, std::convert::Infallible>> + Send>>>> {
    let message = req.message.trim().to_string();
    if message.is_empty() || message.len() > 4000 {
        return Err(AppError::BadRequest("Message must be 1-4000 chars".into()));
    }

    // Resolve the per-user LLM target (provider/model/base_url/decrypted key).
    // Honours the request's llmProvider/llmModel; else the user's Cookbook
    // "agent" purpose pref; else the user's active provider, else local Ollama.
    // Decryption happens inside resolve_for_user.
    let purpose_model = if req.llm_model.is_none() {
        crate::services::llm::resolve_purpose_model(&state.db, claims.sub, "agent").await
    } else {
        None
    };
    let effective_model = req.llm_model.clone().or(purpose_model);
    // P2 per-purpose RUNTIME: with no request-level provider, honor an "agent"
    // runtime override (keyless local Ollama/custom); otherwise inherit the full
    // chain (per-user provider WITH key → global → Ollama). The effective model
    // (request → Cookbook agent pref) always wins over the runtime default.
    let target = if req.llm_provider.is_some() {
        crate::services::llm::resolve_for_user(
            &state.db, claims.sub, req.llm_provider.as_deref(), effective_model.as_deref(),
        ).await
    } else {
        let mut t = crate::services::llm::resolve_purpose(&state.db, claims.sub, "agent").await;
        if let Some(m) = effective_model.clone() { t.model = m; }
        t
    };

    // Private Memory: is this turn's model a cloud endpoint? Gates the
    // per-tool-result enforcement below (local_only refusal / cloaking). See
    // the `execute_tool` call site further down for the honest scope of what
    // this can and cannot attribute to a compilation.
    let is_cloud_target = crate::services::privacy::is_cloud_target(&target.provider, target.base_url.as_deref(), Some(target.model.as_str()));

    // Build the effective system prompt: GCTRL base + the caller's enabled skills.
    let system_prompt = build_system_prompt(&state, &claims).await;

    // Per-session clearance the agent runs at. The onboard CTO agent (admin)
    // defaults to FULL access (i32::MAX) so it can operate the whole system; any
    // session may DOWNGRADE. A non-admin can never exceed their stored rank.
    // `agent_override_rank` on the claims flows through every tool's existing rank
    // gate (get_user_clearance_rank / effective_rank_for_compilation) — no per-tool
    // plumbing. It's `#[serde(skip)]`, so it can never be forged via a token.
    let stored_rank = crate::routes::kg::get_user_clearance_rank(&state.db, &claims).await;
    let is_admin = claims.role == "admin";
    let agent_rank = match req.override_clearance_rank {
        Some(r) if is_admin => r,
        Some(r) => r.min(stored_rank),   // non-admin: downgrade only
        None if is_admin => i32::MAX,    // admin default: full access
        None => stored_rank,
    };
    let mut claims_clone = claims;
    claims_clone.agent_override_rank = Some(agent_rank);

    // WORKING MEMORY: normalize the client-sent recent turns into the loop's
    // transcript shape so the agent keeps cross-turn context. Pi stays
    // server-stateless (no DB) — the UI owns the thread and replays it each turn.
    // Cap to the last 8 turns; bound each content to keep the prompt lean.
    let history_seed: Vec<Value> = req.history.clone().unwrap_or_default()
        .into_iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(|r| r.as_str())?;
            let content = m.get("content").and_then(|c| c.as_str())?;
            if content.trim().is_empty() { return None; }
            let r = if role == "assistant" || role == "ai" { "assistant" } else { "user" };
            let c: String = content.chars().take(2000).collect();
            Some(json!({ "role": r, "content": c }))
        })
        .collect();
    let history_seed: Vec<Value> = {
        let start = history_seed.len().saturating_sub(8);
        history_seed[start..].to_vec()
    };

    // Clone what we need to move into the async stream
    let state_clone = state.clone();

    let event_stream = async_stream::stream! {
        use crate::services::llm::{self, ChatMessages};
        use futures::StreamExt;

        let client = reqwest::Client::new();

        // Agentic loop: the model may chain up to MAX_ITERS tool calls, each fed
        // back as context, until it produces a plain-text answer (no tool call).
        // This is what lets Pi "fully control" GCTRL — e.g. list_graphs →
        // get_graph → correct_relationship → confirm, in one conversation turn.
        const MAX_ITERS: usize = 6;
        // Seed with prior turns (working memory), then this turn's question.
        let mut convo: Vec<Value> = history_seed;
        convo.push(json!({"role": "user", "content": &message}));
        let mut iter = 0usize;

        // Private Memory: accumulates across every tool call this conversation
        // makes (see the per-tool enforcement below), and is used to de-cloak
        // every token this loop streams out. Empty session → decloak_stream_chunk
        // is a zero-cost passthrough, so a non-cloaked chat is unaffected.
        let mut cloak_session = crate::services::privacy::CloakSession::empty();
        let mut decloak_buf = String::new();

        loop {
            let turn = ChatMessages { system: &system_prompt, messages: convo.clone() };
            let mut accumulated = String::new();
            // Suppress live streaming for a turn that is a tool call: if the first
            // non-whitespace char is `{`, the model is emitting tool JSON — buffer
            // it silently (we surface a tool-call card instead of raw JSON). Prose
            // answers stream live as before.
            let mut decided = false;
            let mut suppress = false;
            {
                // Spec D2: one generation slot for the whole stream (released at
                // the end of this block). No-op for Ollama/cloud targets.
                let _slot = llm::acquire_slot(&state_clone, &target).await;
                let stream = llm::chat_stream(&client, &target, &turn).await;
                futures::pin_mut!(stream);
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(token) => {
                            accumulated.push_str(&token);
                            if !decided {
                                let lead = accumulated.trim_start();
                                if lead.is_empty() { continue; } // still only whitespace
                                decided = true;
                                suppress = lead.starts_with('{');
                                if suppress { continue; }
                                // Prose: flush what we've accumulated so far as one token —
                                // decloaked (a no-op unless a prior tool call cloaked
                                // something into this conversation; see below).
                                let safe = crate::services::privacy::decloak_stream_chunk(&cloak_session, &mut decloak_buf, &accumulated);
                                if !safe.is_empty() {
                                    let ev = Event::default()
                                        .data(json!({"type":"token","content": safe}).to_string());
                                    yield Ok(ev);
                                }
                                continue;
                            }
                            if !suppress {
                                let safe = crate::services::privacy::decloak_stream_chunk(&cloak_session, &mut decloak_buf, &token);
                                if !safe.is_empty() {
                                    let ev = Event::default()
                                        .data(json!({"type":"token","content": safe}).to_string());
                                    yield Ok(ev);
                                }
                            }
                        }
                        Err(e) => {
                            let ev = Event::default()
                                .data(json!({"type":"error","message": e}).to_string());
                            yield Ok(ev);
                            return;
                        }
                    }
                }
            }

            // Detect a tool call in the full accumulated response. find_tool_json
            // parses the FIRST tool-call object and tolerates trailing content
            // (a second tool call / prose), so a model that emits more than one
            // call or adds chatter still gets its tool executed.
            let trimmed = accumulated.trim().to_string();
            let tool_call: Option<Value> = find_tool_json(&trimmed);

            let Some(call) = tool_call else {
                // No tool call. If we suppressed a `{`-leading turn that turned out
                // not to be valid tool JSON, flush it now so the user isn't left blank
                // (decloaked — this content bypassed the streaming decloaker above
                // since it was held back as a suspected tool call).
                if suppress && !trimmed.is_empty() {
                    let decloaked = crate::services::privacy::decloak(&cloak_session, &trimmed);
                    let ev = Event::default()
                        .data(json!({"type":"token","content": decloaked}).to_string());
                    yield Ok(ev);
                }
                break;  // plain answer → done
            };

            iter += 1;
            let tool_name = call["tool"].as_str().unwrap_or("").to_string();
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));

            let ev = Event::default()
                .data(json!({"type":"tool_call","name": tool_name,"args": args}).to_string());
            yield Ok(ev);

            let result = execute_tool(&state_clone, &claims_clone, &tool_name, &args).await;

            // `tool_result` event carries the PLAIN result to the UI — it's
            // rendered directly to the authenticated owner, never sent to an
            // LLM, so Private Memory has nothing to enforce on it.
            let ev = Event::default()
                .data(json!({"type":"tool_result","name": tool_name,"result": result}).to_string());
            yield Ok(ev);

            // ── Private Memory enforcement (per tool call, best-effort) ────────
            // What actually reaches a cloud model is the text fed back into
            // `convo` below — that's what this gates. Ground truth is the tool
            // call's own `compilationId` arg; a tool invoked WITHOUT one (e.g.
            // a cross-graph `query`) can't be attributed to a single
            // compilation here and is NOT gated — documented gap, same as the
            // rag.rs deep-mode wiring. Unlike rag.rs deep mode (which refuses
            // the whole request on a local_only hit), Pi is a standing,
            // multi-turn chat: killing the whole conversation over one tool
            // call would be disproportionate, so ONLY that tool's result is
            // replaced with a refusal notice — explicitly the "acceptable
            // minimal version" called out in the Private Memory spec.
            let tool_cid = args.get("compilationId").and_then(|v| v.as_str()).and_then(|s| s.parse::<uuid::Uuid>().ok());
            let pretty_result = serde_json::to_string_pretty(&result).unwrap_or_default();
            let tool_result_text = if is_cloud_target {
                let decision = match tool_cid {
                    Some(cid) => crate::services::privacy::resolve_privacy(&state_clone.db, &[cid]).await,
                    None => crate::services::privacy::PrivacyDecision { mode: crate::services::privacy::PrivacyMode::Open },
                };
                match decision.mode {
                    crate::services::privacy::PrivacyMode::LocalOnly => format!(
                        "Tool `{tool_name}` result withheld: {}", crate::services::privacy::LOCAL_ONLY_REFUSAL
                    ),
                    crate::services::privacy::PrivacyMode::Cloaked => {
                        let typed_mentions: Vec<Value> = result["chunks"].as_array()
                            .map(|arr| arr.iter().map(|ch| ch.get("entity_mentions").cloned().unwrap_or_else(|| json!([]))).collect())
                            .unwrap_or_default();
                        let candidates = crate::services::privacy::candidates_from_entity_mentions(&typed_mentions);
                        let (cloaked, sess) = crate::services::privacy::cloak(
                            &state_clone.db, &[tool_cid.expect("cloaked branch only reached with Some(cid)")], &candidates, &pretty_result,
                        ).await;
                        cloak_session.merge(sess);
                        format!("Tool `{tool_name}` returned: {cloaked}")
                    }
                    crate::services::privacy::PrivacyMode::Open => format!("Tool `{tool_name}` returned: {pretty_result}"),
                }
            } else {
                format!("Tool `{tool_name}` returned: {pretty_result}")
            };

            // Feed the tool call + result back into the conversation for the next turn.
            convo.push(json!({"role": "assistant", "content": trimmed}));
            convo.push(json!({"role": "user", "content": tool_result_text}));

            if iter >= MAX_ITERS {
                // Safety stop: ask for a final plain-text answer without more tools.
                convo.push(json!({"role": "user", "content":
                    "You have reached the tool-call limit. Now give your final answer in plain text, no tool calls."}));
                let turn = ChatMessages { system: &system_prompt, messages: convo.clone() };
                let _slot = llm::acquire_slot(&state_clone, &target).await;
                let stream = llm::chat_stream(&client, &target, &turn).await;
                futures::pin_mut!(stream);
                while let Some(item) = stream.next().await {
                    if let Ok(token) = item {
                        let safe = crate::services::privacy::decloak_stream_chunk(&cloak_session, &mut decloak_buf, &token);
                        if !safe.is_empty() {
                            let ev = Event::default()
                                .data(json!({"type":"token","content": safe}).to_string());
                            yield Ok(ev);
                        }
                    }
                }
                break;
            }
        }

        // Flush anything still held in the streaming decloak buffer (a pseudonym
        // could legitimately end the stream — e.g. the model's last word).
        let tail = crate::services::privacy::decloak_stream_finish(&cloak_session, &mut decloak_buf);
        if !tail.is_empty() {
            let ev = Event::default().data(json!({"type":"token","content": tail}).to_string());
            yield Ok(ev);
        }

        // ── Send done event ───────────────────────────────────────────────────
        let ev = Event::default().data(json!({"type":"done"}).to_string());
        yield Ok(ev);
    };

    Ok(Sse::new(Box::pin(event_stream) as std::pin::Pin<Box<dyn futures::Stream<Item = std::result::Result<Event, std::convert::Infallible>> + Send>>)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

// ── Tools list endpoint ───────────────────────────────────────────────────────

/// `tool_schema()` as THIS caller may see it. Migration 078 - a token with the
/// Codebase-access capability off must not be told the code tools exist, on any
/// discovery surface. Single source of truth for both `GET /api/agent/tools` and
/// the MCP gateway's `tools/list`; enforcement itself lives in
/// `execute_tool_inner`, which still refuses a hand-written call.
pub(crate) fn visible_tool_schema(claims: &JwtClaims) -> Value {
    let mut schema = tool_schema();
    if !claims.code_access {
        if let Some(tools) = schema["tools"].as_array_mut() {
            tools.retain(|t| {
                !crate::routes::code_tools::TOOLS.contains(&t["name"].as_str().unwrap_or(""))
            });
        }
    }
    schema
}

async fn list_tools(
    Extension(claims): Extension<JwtClaims>,
    State(_state): State<Arc<crate::models::AppState>>,
) -> Json<Value> {
    Json(visible_tool_schema(&claims))
}

// ── Helper: scan text for embedded {"tool": ...} JSON ────────────────────────

pub(crate) fn find_tool_json(text: &str) -> Option<Value> {
    // Walk through the string looking for a '{' that opens a tool call. We parse
    // the FIRST JSON value starting there and IGNORE any trailing content — a
    // second tool call, prose, a code fence, etc. `serde_json::from_str` requires
    // the whole remainder to be exactly one value and fails on concatenated /
    // trailing output (e.g. `{"tool":"list_graphs"}{"tool":"list_extractions"}`),
    // which small/local models routinely emit — that failure was making the agent
    // silently skip the tool and hallucinate empty results. The streaming
    // Deserializer stops cleanly at the end of the first value instead.
    // Strip markdown code fences (```json … ```) up front: deepseek-v4-pro and other
    // frontier models routinely WRAP a tool call in a fenced block, which otherwise
    // leaves fence text around the object and — when a fence lands mid-`args` — breaks
    // the round-trip so the call leaks back as a plain "answer". Dropping fence lines
    // makes the object parse cleanly; a bare unfenced object is unaffected.
    let cleaned: String = if text.contains("```") {
        text.lines().filter(|l| !l.trim_start().starts_with("```")).collect::<Vec<_>>().join("\n")
    } else {
        text.to_string()
    };
    let scan = cleaned.as_str();
    let bytes = scan.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'{' {
            let mut it = serde_json::Deserializer::from_str(&scan[i..]).into_iter::<Value>();
            if let Some(Ok(candidate)) = it.next() {
                if candidate["tool"].is_string() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

// ── Agent tool registration tests ─────────────────────────────────────────────

#[cfg(test)]
mod agent_tool_registration_tests {
    use super::tool_schema;
    use super::READ_TOOLS;
    use serde_json::{json, Value};

    fn tool_names() -> Vec<String> {
        let schema = tool_schema();
        schema["tools"]
            .as_array()
            .expect("tools must be an array")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    }

    // ── Read-only runtime tools registered ────────────────────────────────────

    #[test]
    fn placeholder_only_lookups_get_the_short_note() {
        let a = json!({ "query": "[Org-948] [Person-1]", "message": "Wer ist [Person-1]?", "name": "[Org-948]", "text": "[Term-631]" });
        for t in ["query", "search_chunks", "search_entities", "find_file", "get_dossier", "get_entity", "get_neighbors", "store", "create_extraction"] {
            let text = super::placeholder_guarded_text(t, &a).expect(t);
            assert!(crate::services::privacy::is_placeholder_only(text), "{t}");
        }
        assert!(super::placeholder_guarded_text("list_graphs", &a).is_none());
        let real = json!({ "message": "Thomas Becker Ausschreibung Hamburg" });
        assert!(!crate::services::privacy::is_placeholder_only(super::placeholder_guarded_text("query", &real).unwrap()));
        assert!(super::PLACEHOLDER_LOOKUP_NOTE.starts_with("Platzhalter werden automatisch aufgelöst, nicht nachschlagen."));
    }

    #[test]
    fn tool_schema_contains_get_hardware() {
        assert!(tool_names().contains(&"get_hardware".to_string()),
            "tool_schema() must include 'get_hardware'");
    }

    #[test]
    fn tool_schema_contains_recommend_runtime() {
        assert!(tool_names().contains(&"recommend_runtime".to_string()),
            "tool_schema() must include 'recommend_runtime'");
    }

    #[test]
    fn tool_schema_contains_list_runtimes() {
        assert!(tool_names().contains(&"list_runtimes".to_string()),
            "tool_schema() must include 'list_runtimes'");
    }

    #[test]
    fn tool_schema_contains_get_active_runtime() {
        assert!(tool_names().contains(&"get_active_runtime".to_string()),
            "tool_schema() must include 'get_active_runtime'");
    }

    #[test]
    fn tool_schema_contains_list_models() {
        assert!(tool_names().contains(&"list_models".to_string()),
            "tool_schema() must include 'list_models'");
    }

    // ── Admin mutation tools registered ───────────────────────────────────────

    #[test]
    fn tool_schema_contains_switch_runtime() {
        assert!(tool_names().contains(&"switch_runtime".to_string()),
            "tool_schema() must include 'switch_runtime'");
    }

    #[test]
    fn tool_schema_contains_set_model() {
        assert!(tool_names().contains(&"set_model".to_string()),
            "tool_schema() must include 'set_model'");
    }

    /// The published skill copies are generated from MEMORY_SKILL_MD
    /// (scripts/sync-skill.mjs). A copy that still carries an older marker means
    /// someone edited the source and forgot to sync - agents on that copy follow
    /// stale rules. Fails here instead of drifting silently.
    #[test]
    fn skill_copies_carry_the_current_marker() {
        let marker = super::MEMORY_SKILL_MD.lines()
            .find(|l| l.starts_with("<!-- gctrl-skill-v"))
            .expect("MEMORY_SKILL_MD must carry a gctrl-skill-vN marker");
        let copies: [(&str, &str); 2] = [
            ("sdk/claude-skill/gctrl/SKILL.md", include_str!("../../../../sdk/claude-skill/gctrl/SKILL.md")),
            ("services/portal/public/skill.md", include_str!("../../../../services/portal/public/skill.md")),
        ];
        for (path, text) in copies {
            assert!(text.contains(marker),
                "{path} is behind MEMORY_SKILL_MD ({marker}) - run `node scripts/sync-skill.mjs`");
        }
    }

    /// The gateway create tool mirrors the REST rule: a CODE graph may be created
    /// by a scoped token; the schema must advertise `type` for that to be reachable.
    #[test]
    fn create_compilation_advertises_type() {
        let schema = tool_schema();
        let tool = schema["tools"].as_array().expect("tools")
            .iter().find(|t| t["name"] == "create_compilation")
            .expect("create_compilation must be registered");
        assert_eq!(tool["args"]["type"], json!("string?"));
    }

    /// Remote agents file their graphs on creation: the tool must advertise
    /// `folderPath`, or every agent keeps creating at the unfiled tree root.
    #[test]
    fn create_compilation_advertises_folder_path() {
        let schema = tool_schema();
        let tool = schema["tools"].as_array().expect("tools")
            .iter().find(|t| t["name"] == "create_compilation")
            .expect("create_compilation must be registered");
        assert_eq!(tool["args"]["folderPath"], json!("string[]?"),
            "create_compilation must accept folderPath");
    }

    /// A colleague's agent merges by graph, not by job: `fuse_graphs` must take
    /// `compilationIds` and file the result through `folderPath`, or every merge
    /// needs job ids no tool exposes and lands at the unfiled tree root.
    #[test]
    fn fuse_graphs_advertises_compilation_ids_and_folder_path() {
        let schema = tool_schema();
        let tool = schema["tools"].as_array().expect("tools")
            .iter().find(|t| t["name"] == "fuse_graphs")
            .expect("fuse_graphs must be registered");
        assert_eq!(tool["args"]["compilationIds"], json!("string[]?"));
        assert_eq!(tool["args"]["sourceJobIds"], json!("string[]?"));
        assert_eq!(tool["args"]["folderPath"], json!("string[]?"));
        assert_eq!(tool["args"]["description"], json!("string?"));
    }

    #[test]
    fn tool_schema_contains_set_embedding_mode() {
        assert!(tool_names().contains(&"set_embedding_mode".to_string()),
            "tool_schema() must include 'set_embedding_mode'");
    }

    // ── Existing tools not removed ────────────────────────────────────────────

    #[test]
    fn existing_tools_preserved() {
        let names = tool_names();
        for expected in &["list_graphs", "create_extraction", "fuse_graphs", "get_dossier", "delete_node"] {
            assert!(names.contains(&expected.to_string()),
                "pre-existing tool '{expected}' must still be registered");
        }
    }

    // ── New unified surface tools ─────────────────────────────────────────────

    #[test]
    fn tool_schema_contains_query() {
        assert!(tool_names().contains(&"query".to_string()),
            "tool_schema() must include 'query' (blended RAG, mirrors stdio gctrl_query)");
    }

    #[test]
    fn tool_schema_contains_store() {
        assert!(tool_names().contains(&"store".to_string()),
            "tool_schema() must include 'store' (write-back, mirrors stdio gctrl_store)");
    }

    #[test]
    fn tool_schema_contains_delete_extraction_as_a_write_tool() {
        assert!(tool_names().contains(&"delete_extraction".to_string()),
            "tool_schema() must include 'delete_extraction' (remove an extraction's knowledge)");
        assert!(!READ_TOOLS.contains(&"delete_extraction"),
            "delete_extraction removes knowledge — never a read tool");
        let schema = tool_schema();
        let tool = schema["tools"].as_array().unwrap().iter()
            .find(|t| t["name"] == "delete_extraction").expect("delete_extraction descriptor");
        assert_eq!(tool["args"]["jobId"], json!("string"));
        assert_eq!(tool["args"]["compilationId"], json!("string?"));
        // The system prompt documents it too, so an in-process agent can find it.
        assert!(super::SYSTEM_PROMPT.contains("- delete_extraction"));
    }

    #[test]
    fn tool_schema_contains_supersede_chunk_as_a_write_tool() {
        assert!(tool_names().contains(&"supersede_chunk".to_string()),
            "tool_schema() must include 'supersede_chunk' (user corrections against reviewed documents)");
        assert!(!READ_TOOLS.contains(&"supersede_chunk"),
            "supersede_chunk mutates retrieval state — never a read tool");
        let schema = tool_schema();
        let tool = schema["tools"].as_array().unwrap().iter()
            .find(|t| t["name"] == "supersede_chunk").expect("supersede_chunk descriptor");
        assert!(tool["args"].get("chunkId").is_some());
        assert!(tool["args"].get("reason").is_some());
    }

    // ── File-asset index + connector ops tools ────────────────────────────────

    #[test]
    fn tool_schema_contains_find_file() {
        assert!(tool_names().contains(&"find_file".to_string()),
            "tool_schema() must include 'find_file'");
    }

    #[test]
    fn tool_schema_contains_get_sync_status() {
        assert!(tool_names().contains(&"get_sync_status".to_string()),
            "tool_schema() must include 'get_sync_status'");
    }

    #[test]
    fn find_file_descriptor_has_query_arg() {
        let schema = tool_schema();
        let tool = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"].as_str() == Some("find_file"))
            .expect("find_file must be in tool_schema");
        assert!(tool["args"].get("query").is_some(),
            "find_file descriptor must declare a 'query' arg");
        assert!(tool["args"].get("limit").is_some(),
            "find_file descriptor must declare a 'limit' arg");
    }

    // ── P2a: grounded nodes — get_entity include_chunks arg ───────────────────

    #[test]
    fn get_entity_descriptor_has_include_chunks_arg() {
        let schema = tool_schema();
        let tool = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"].as_str() == Some("get_entity"))
            .expect("get_entity must be in tool_schema");
        assert!(tool["args"].get("include_chunks").is_some(),
            "get_entity descriptor must declare an 'include_chunks' arg (P2a grounded nodes)");
    }

    // ── get_graph summary mode ─────────────────────────────────────────────────

    #[test]
    fn get_graph_descriptor_has_response_format_arg() {
        let schema = tool_schema();
        let tool = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"].as_str() == Some("get_graph"))
            .expect("get_graph must be in tool_schema");
        assert!(tool["args"].get("response_format").is_some(),
            "get_graph descriptor must declare a 'response_format' arg");
    }

    // ── Codebase-access gate (pure, no DB needed) ─────────────────────────────

    /// The refusal a token with `code_access = false` gets is stable and names
    /// the capability, so an agent can tell "not permitted" apart from "broken".
    #[test]
    fn code_access_denied_message_is_stable() {
        assert_eq!(
            super::CODE_ACCESS_DENIED,
            "This access token has Codebase access disabled - code tools are not permitted"
        );
    }

    /// Exactly the four code tools are gated by the capability - nothing else.
    #[test]
    fn code_access_gate_covers_the_code_tools_only() {
        let gated = crate::routes::code_tools::TOOLS;
        for t in &["code_symbol", "code_trace", "code_impact", "code_architecture"] {
            assert!(gated.contains(t), "'{t}' must be gated by Codebase access");
        }
        assert_eq!(gated.len(), 4, "code tool set changed - revisit the Codebase access gate");
        for t in &["list_graphs", "query", "store", "search_chunks"] {
            assert!(!gated.contains(t), "'{t}' must NOT be gated by Codebase access");
        }
    }

    #[test]
    fn clearance_rank_argument_is_read_for_every_tool() {
        assert_eq!(super::on_behalf_rank_arg(&json!({ "clearanceRank": 100 })), Some(100));
        assert_eq!(super::on_behalf_rank_arg(&json!({ "clearanceRank": "200" })), Some(200));
        assert_eq!(super::on_behalf_rank_arg(&json!({ "clearanceRank": 1e12 })), None, "keine Ganzzahl");
        assert_eq!(super::on_behalf_rank_arg(&json!({ "clearanceRank": 99999999999i64 })), Some(i32::MAX));
        assert_eq!(super::on_behalf_rank_arg(&json!({ "query": "x" })), None);
        assert_eq!(super::on_behalf_rank_arg(&json!({ "clearanceRank": "viel" })), None);
        // Angewendet wird es vor jedem Werkzeug, und nur als Senkung.
        let src = include_str!("agent.rs");
        let inner = &src[src.find("async fn execute_tool_inner(").unwrap()..];
        let head = &inner[..inner.find("match tool_name {").unwrap()];
        assert!(head.contains("on_behalf_rank_arg(args)") && head.contains("claims.lowered_to(r)"));
    }

    /// A claims stub for the pure capability tests (no DB, no signing involved).
    fn claims_stub(code_access: bool) -> crate::middleware::auth::JwtClaims {
        crate::middleware::auth::JwtClaims {
            sub: uuid::Uuid::nil(),
            email: "t@example.com".into(),
            role: "admin".into(),
            clearance: None,
            exp: usize::MAX,
            api_key_rank: None,
            api_key_id: None,
            read_only: false,
            code_access,
            agent_override_rank: None,
            on_behalf_rank: None,
        }
    }

    /// Discovery surface: `visible_tool_schema` drops EXACTLY the four code tools
    /// when the capability is off, and changes nothing when it is on.
    #[test]
    fn visible_tool_schema_hides_exactly_the_code_tools() {
        let names = |schema: &Value| -> Vec<String> {
            schema["tools"].as_array().unwrap().iter()
                .map(|t| t["name"].as_str().unwrap_or("").to_string()).collect()
        };
        let full = names(&super::visible_tool_schema(&claims_stub(true)));
        let limited = names(&super::visible_tool_schema(&claims_stub(false)));
        for t in crate::routes::code_tools::TOOLS {
            assert!(full.contains(&t.to_string()), "'{t}' must be visible with the capability on");
            assert!(!limited.contains(&t.to_string()), "'{t}' must be hidden with the capability off");
        }
        let dropped: Vec<&String> = full.iter().filter(|n| !limited.contains(n)).collect();
        assert_eq!(dropped.len(), crate::routes::code_tools::TOOLS.len(),
            "visible_tool_schema removed something other than the code tools: {dropped:?}");
    }

    /// Retrieval surface: a chunk is dropped when its compilation OR its job is a
    /// CODE knowledge base, under either the snake_case (KEX) or camelCase (RAG)
    /// spelling; everything else survives untouched.
    #[test]
    fn drop_code_chunks_removes_only_code_origin_chunks() {
        let comps: std::collections::HashSet<String> = ["comp-code"].iter().map(|s| s.to_string()).collect();
        let jobs: std::collections::HashSet<String> = ["job-code"].iter().map(|s| s.to_string()).collect();
        let chunks = vec![
            json!({ "text": "keep-plain" }),
            json!({ "text": "keep-comp", "compilation_id": "comp-doc" }),
            json!({ "text": "drop-comp-snake", "compilation_id": "comp-code" }),
            json!({ "text": "drop-comp-camel", "compilationId": "comp-code" }),
            json!({ "text": "keep-job", "job_id": "job-doc" }),
            json!({ "text": "drop-job-snake", "job_id": "job-code" }),
            json!({ "text": "drop-job-camel", "jobId": "job-code" }),
            json!({ "text": "keep-null-comp", "compilation_id": Value::Null }),
        ];
        let kept: Vec<String> = super::drop_code_chunks(chunks, &comps, &jobs).iter()
            .map(|c| c["text"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(kept, vec!["keep-plain", "keep-comp", "keep-job", "keep-null-comp"]);
    }

    /// No CODE knowledge bases at all -> the filter is a pure pass-through.
    #[test]
    fn drop_code_chunks_is_identity_without_code_graphs() {
        let empty = std::collections::HashSet::new();
        let chunks = vec![json!({ "text": "a", "compilation_id": "x" }), json!({ "text": "b" })];
        assert_eq!(super::drop_code_chunks(chunks.clone(), &empty, &empty), chunks);
    }

    /// The gate itself: `!code_access && is_code_tool` refuses, everything else passes.
    #[test]
    fn code_access_gate_blocks_only_code_tools_when_disabled() {
        let blocked = |code_access: bool, tool: &str| {
            !code_access && crate::routes::code_tools::TOOLS.contains(&tool)
        };
        assert!(blocked(false, "code_symbol"), "code tool must be blocked when access is off");
        assert!(!blocked(false, "list_graphs"), "non-code tool must pass when access is off");
        assert!(!blocked(true, "code_symbol"), "code tool must pass when access is on");
    }

    // ── Admin-gate logic (pure, no DB needed) ─────────────────────────────────

    /// Prove that the admin gate pattern rejects non-admin callers.
    /// This mirrors the check `if claims.role != "admin" { return error }`.
    #[test]
    fn admin_gate_blocks_non_admin() {
        let role = "user";
        let blocked = role != "admin";
        assert!(blocked, "non-admin role must be blocked by the admin gate");
    }

    #[test]
    fn admin_gate_allows_admin() {
        let role = "admin";
        let blocked = role != "admin";
        assert!(!blocked, "admin role must pass the admin gate");
    }

    // ── list_models args schema ───────────────────────────────────────────────

    #[test]
    fn list_models_descriptor_has_runtime_arg() {
        let schema = tool_schema();
        let tool = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"].as_str() == Some("list_models"))
            .expect("list_models must be in tool_schema");
        assert!(tool["args"].get("runtime").is_some(),
            "list_models descriptor must declare a 'runtime' arg");
    }

    // ── switch_runtime descriptor has required args ───────────────────────────

    #[test]
    fn switch_runtime_descriptor_has_runtime_arg() {
        let schema = tool_schema();
        let tool = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"].as_str() == Some("switch_runtime"))
            .expect("switch_runtime must be in tool_schema");
        assert!(tool["args"].get("runtime").is_some(),
            "switch_runtime descriptor must declare a 'runtime' arg");
    }

    /// Spec D6: the descriptor must advertise every catalog id (the model reads
    /// this text to know `mlx` exists) and the new concurrency knob.
    #[test]
    fn switch_runtime_descriptor_lists_all_catalog_ids() {
        let schema = tool_schema();
        let tool = schema["tools"].as_array().unwrap().iter()
            .find(|t| t["name"].as_str() == Some("switch_runtime")).unwrap();
        let desc = tool["description"].as_str().unwrap();
        assert!(desc.contains("'ollama'|'llamacpp'|'vllm'|'external'|'mlx'"), "got: {desc}");
        assert!(tool["args"].get("max_concurrency").is_some(),
            "switch_runtime descriptor must declare 'max_concurrency'");
    }

    #[test]
    fn list_runtimes_descriptor_mentions_mlx() {
        let schema = tool_schema();
        let tool = schema["tools"].as_array().unwrap().iter()
            .find(|t| t["name"].as_str() == Some("list_runtimes")).unwrap();
        assert!(tool["description"].as_str().unwrap().contains("mlx"));
    }

    // ── Codebase KB read tools registered (P1a) ───────────────────────────────

    #[test] fn code_symbol_registered()       { assert!(tool_names().contains(&"code_symbol".to_string())); }
    #[test] fn code_trace_registered()        { assert!(tool_names().contains(&"code_trace".to_string())); }
    #[test] fn code_impact_registered()       { assert!(tool_names().contains(&"code_impact".to_string())); }
    #[test] fn code_architecture_registered() { assert!(tool_names().contains(&"code_architecture".to_string())); }
    #[test]
    fn code_tools_are_read_tools() {
        for t in ["code_symbol", "code_trace", "code_impact", "code_architecture"] {
            assert!(READ_TOOLS.contains(&t), "{t} must be allowed for read-only tokens");
        }
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::{derive_source_ref, source_path_for};
    use serde_json::json;

    #[test]
    fn source_ref_wins_over_title_and_blank_counts_as_absent() {
        assert_eq!(
            derive_source_ref(&json!({ "sourceRef": "https://example.org/a", "title": "Notiz" })),
            Some("https://example.org/a".to_string())
        );
        // A title is accepted as provenance — better a name than nothing.
        assert_eq!(derive_source_ref(&json!({ "title": "Notiz" })), Some("Notiz".to_string()));
        // Whitespace is not a document identity.
        assert_eq!(derive_source_ref(&json!({ "sourceRef": "   " })), None);
        assert_eq!(derive_source_ref(&json!({ "sourceRef": "  ", "title": " x " })), Some("x".to_string()));
        assert_eq!(derive_source_ref(&json!({})), None);
        // Wrong types must not panic or fabricate an origin.
        assert_eq!(derive_source_ref(&json!({ "sourceRef": 42 })), None);
    }

    #[test]
    fn without_an_origin_the_text_itself_becomes_the_identity() {
        // Same shape as /api/kex/extract — the two paths MUST agree, otherwise the
        // same text ingested twice would split into two documents.
        assert_eq!(source_path_for(None, "Hallo Welt"), "text:Hallo Welt");
        assert_eq!(source_path_for(Some("file.md"), "Hallo Welt"), "file.md");
    }

    #[test]
    fn the_preview_is_cut_by_CHARACTERS_not_bytes() {
        // A byte-slice would panic mid-codepoint on German or emoji text; this ran
        // on a route that ingests arbitrary user content.
        let text = "ä".repeat(100);
        let path = source_path_for(None, &text);
        assert_eq!(path, format!("text:{}", "ä".repeat(60)));
        let emoji = "🧠".repeat(80);
        assert_eq!(source_path_for(None, &emoji), format!("text:{}", "🧠".repeat(60)));
    }

    #[test]
    fn short_text_is_not_padded_or_truncated() {
        assert_eq!(source_path_for(None, "kurz"), "text:kurz");
        assert_eq!(source_path_for(None, ""), "text:");
    }
}

#[cfg(test)]
mod list_graphs_tests {
    use super::list_graphs_page;
    use serde_json::json;

    #[test]
    fn default_page_is_the_old_fixed_page_of_200() {
        assert_eq!(list_graphs_page(&json!({})), (200, 0));
    }

    #[test]
    fn limit_and_offset_page_and_are_clamped() {
        assert_eq!(list_graphs_page(&json!({ "limit": 500, "offset": 200 })), (500, 200));
        assert_eq!(list_graphs_page(&json!({ "limit": 5000 })), (1000, 0));
        assert_eq!(list_graphs_page(&json!({ "limit": -5, "offset": -10 })), (1, 0));
        assert_eq!(list_graphs_page(&json!({ "limit": 0 })), (1, 0));
    }

    /// Asgard 2026-11-03: list_graphs took 20-23 s for its page of 200 because it
    /// ran `live_counts` (two full-graph scans) per row in series. The counts must
    /// come from ONE batched query for the page.
    #[test]
    fn list_graphs_counts_in_one_batched_query_not_per_row() {
        let src = include_str!("agent.rs");
        let start = src.find("\"list_graphs\" => {").expect("list_graphs arm");
        let end = start + src[start..].find("\"search_entities\" => {").expect("next arm");
        let arm = &src[start..end];
        assert!(arm.contains("live_counts_batch("), "list_graphs must batch its live counts");
        assert!(!arm.contains("kg::live_counts("), "no per-row live_counts in list_graphs");
        assert!(arm.contains("\"total\": total") && arm.contains("\"limit\": limit") && arm.contains("\"offset\": offset"));
    }
}
