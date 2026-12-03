"""An endpoint that does blocking work must not run on the event loop.

uvicorn serves every request of this worker from one event loop. An
``async def`` endpoint that calls a blocking client (psycopg2, the Qdrant
client, requests) or a blocking pipeline step holds that loop until it returns,
and nothing else is answered meanwhile: ``/lessons/recurring`` ran about one
Qdrant query per second for each hot lesson, ``/search`` waited behind it, the
API gave up after 10 s and returned no passages. A plain ``def`` endpoint runs
in the threadpool, as does work handed to ``run_in_threadpool``.

Source guard over main.py (not importable offline). It reads call names, so it
sees a blocking call written in the endpoint body and the known blocking
helpers of this module; a new helper that blocks has to be added to the list.
"""

import ast
import pathlib

SRC = (pathlib.Path(__file__).resolve().parents[1] / "src" / "main.py").read_text(encoding="utf-8")

ROUTE_DECORATORS = tuple(f"app.{verb}(" for verb in ("get", "post", "put", "delete", "patch", "api_route"))

# Blocking calls, matched on the dotted call name.
BLOCKING_EXACT = {
    "psycopg2.connect", "requests.get", "requests.post", "time.sleep",
    # helpers of main.py that do blocking I/O or run the pipeline
    "run_pipeline", "check_credits", "resolve_classification", "extract_text",
}
BLOCKING_METHODS = (
    ".retrieve", ".query_points", ".scroll", ".get_collections", ".fetchall",
    ".ping", ".build_graph",
)
# Client objects whose .search/.execute/.connect block (not re.search and the like).
BLOCKING_ON_CLIENTS = {
    "qc.search", "_qc.search", "cur.execute", "kg.connect", "conn.cursor",
}

# Still on the event loop, on purpose left alone: it awaits the upload body and
# nothing in the platform calls it (the API hands uploads to the job queue).
KNOWN_ASYNC_BLOCKERS = {"app.post('/upload', response_model=ExtractResponse)"}


def _endpoints(src=SRC):
    for node in ast.walk(ast.parse(src)):
        if not isinstance(node, (ast.AsyncFunctionDef, ast.FunctionDef)):
            continue
        routes = [ast.unparse(d) for d in node.decorator_list if ast.unparse(d).startswith(ROUTE_DECORATORS)]
        if routes:
            yield routes[0], node


def _blocking_calls(node):
    awaited = {id(n.value) for n in ast.walk(node) if isinstance(n, ast.Await)}
    found = []
    for call in ast.walk(node):
        if not isinstance(call, ast.Call) or id(call) in awaited:
            continue
        name = ast.unparse(call.func)
        if name in BLOCKING_EXACT or name in BLOCKING_ON_CLIENTS or name.endswith(BLOCKING_METHODS):
            found.append(name)
    return sorted(set(found))


def _async_offenders(src=SRC):
    return {route: _blocking_calls(node) for route, node in _endpoints(src)
            if isinstance(node, ast.AsyncFunctionDef) and _blocking_calls(node)}


def test_no_async_endpoint_blocks_the_event_loop():
    offenders = {r: c for r, c in _async_offenders().items() if r not in KNOWN_ASYNC_BLOCKERS}
    assert offenders == {}, (
        "async endpoints with blocking calls (declare them `def` or use run_in_threadpool): "
        f"{offenders}"
    )


def test_the_known_exception_is_still_the_only_one_and_still_real():
    # If /upload stops blocking (or disappears), drop it from the list.
    assert set(_async_offenders()) == KNOWN_ASYNC_BLOCKERS


def test_the_endpoints_the_api_calls_run_in_the_threadpool():
    by_route = dict(_endpoints())
    for route in ("app.post('/lessons/recurring')", "app.get('/health')", "app.post('/repo')", "app.post('/search')"):
        assert isinstance(by_route[route], ast.FunctionDef), f"{route} must be a plain def"
    # They still do the work they are there for.
    assert "psycopg2.connect" in _blocking_calls(by_route["app.post('/lessons/recurring')"])
    assert "kg.build_graph" in _blocking_calls(by_route["app.post('/repo')"])


def test_the_guard_sees_blocking_calls_and_ignores_harmless_ones():
    src = (
        "@app.post('/a')\n"
        "async def a():\n"
        "    qc.query_points(x)\n"
        "    requests.get(u)\n"
        "    run_pipeline(t)\n"
        "@app.patch('/b')\n"
        "async def b():\n"
        "    re.search('x', y)\n"
        "    await client.ping()\n"
        "    return await run_in_threadpool(work)\n"
    )
    assert _async_offenders(src) == {"app.post('/a')": ["qc.query_points", "requests.get", "run_pipeline"]}
