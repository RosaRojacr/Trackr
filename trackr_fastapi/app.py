"""A loopback HTTP transport; the Rust service owns all application semantics."""

from contextlib import asynccontextmanager
from importlib.resources import files
import json
import re
from urllib.parse import unquote, urlsplit

import httpx
from fastapi import FastAPI, Request
from starlette.requests import ClientDisconnect
from starlette.responses import JSONResponse, StreamingResponse
from starlette.types import ASGIApp, Receive, Scope, Send


_METHODS = {"get", "post", "put", "patch", "delete", "head", "options", "trace"}
_MUTATIONS = {"POST", "PUT", "PATCH", "DELETE"}
_HOST = re.compile(r"(?:localhost|127\.0\.0\.1|\[::1\])(?::[0-9]+)?\Z")
_REQUEST_HEADERS = {
    b"accept", b"content-type", b"content-encoding", b"range", b"if-range",
    b"if-none-match", b"if-modified-since", b"if-match", b"if-unmodified-since",
    b"sec-fetch-site",
}
_RESPONSE_HEADERS = {
    b"content-type", b"content-length", b"content-encoding", b"content-range",
    b"accept-ranges", b"etag", b"last-modified", b"cache-control", b"expires",
    b"vary", b"allow", b"location", b"content-disposition",
}
_TRANSPORT_ERRORS = {
    502: "Rust backend unavailable; the request may already have taken effect. Do not retry automatically.",
    504: "Rust backend timed out; the request may already have taken effect. Do not retry automatically.",
}


def backend_origin(value: str) -> httpx.URL:
    """Require an explicit numeric HTTP loopback origin, never a proxy URL."""
    if not re.fullmatch(r"http://(?:127\.0\.0\.1|\[::1\])(?::[0-9]+)?", value):
        raise ValueError("backend URL must be an HTTP origin using 127.0.0.1 or [::1], without credentials, path, query, or fragment")
    try:
        parsed = urlsplit(value)
        port = parsed.port
        if port is not None and not 1 <= port <= 65535:
            raise ValueError("port out of range")
        return httpx.URL(value)
    except (ValueError, httpx.InvalidURL) as exc:
        raise ValueError("backend URL has an invalid port") from exc


def listen_address(value: str) -> tuple[str, int]:
    match = re.fullmatch(r"(127\.0\.0\.1|\[::1\]):([0-9]+)", value)
    if not match or not 1 <= int(match[2]) <= 65535:
        raise ValueError("listen address must be 127.0.0.1:PORT or [::1]:PORT, with PORT between 1 and 65535")
    return match[1].strip("[]"), int(match[2])


def _error(status: int, detail: str) -> JSONResponse:
    return JSONResponse({"detail": detail}, status_code=status, headers={"cache-control": "no-store"})


def _safe_target(scope: Scope) -> bool:
    raw = scope.get("raw_path", scope["path"].encode("utf-8"))
    if not raw.startswith(b"/") or raw.startswith(b"//") or b"?" in raw or b"#" in raw:
        return False
    # Check decoded segments as well: URL normalization must not change a route
    # into another route, and static paths must not escape their mounted root.
    decoded = unquote(raw.decode("ascii", errors="replace"))
    return (
        not decoded.startswith("//")
        and "\\" not in decoded
        and not any(ord(char) < 32 or ord(char) == 127 for char in decoded)
        and not any(segment in {".", ".."} for segment in decoded.split("/"))
        and not re.search(r"%2f|%5c", raw.decode("ascii", errors="replace"), re.IGNORECASE)
    )


class _Boundary:
    """Enforce the Rust browser boundary before any route or upstream work."""

    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return
        headers = scope["headers"]
        hosts = [value for key, value in headers if key.lower() == b"host"]
        host = hosts[0].decode("ascii", errors="replace") if len(hosts) == 1 else ""
        if not _HOST.fullmatch(host):
            await _error(400, "Invalid host header")(scope, receive, send)
            return
        if not _safe_target(scope):
            await _error(400, "Invalid request target")(scope, receive, send)
            return
        is_api = scope["path"].startswith("/api/")
        if is_api and scope["method"] in _MUTATIONS:
            origins = [value for key, value in headers if key.lower() == b"origin"]
            expected = f"http://{host}".encode("ascii")
            if origins and (len(origins) != 1 or origins[0] != expected):
                await _error(403, "Origin is not allowed")(scope, receive, send)
                return
            types = [value for key, value in headers if key.lower() == b"content-type"]
            if scope["method"] != "DELETE" and (
                len(types) != 1 or types[0].split(b";", 1)[0].strip() != b"application/json"
            ):
                await _error(415, "Content-Type must be application/json")(scope, receive, send)
                return

        async def guarded_send(message: dict) -> None:
            if message["type"] == "http.response.start" and is_api:
                message["headers"] = [
                    (key, value) for key, value in message.get("headers", [])
                    if key.lower() != b"cache-control" and not key.lower().startswith(b"access-control-")
                ] + [(b"cache-control", b"no-store")]
            await send(message)

        await self.app(scope, receive, guarded_send)


def _contract() -> dict:
    document = json.loads(files("trackr_fastapi").joinpath("openapi.json").read_text(encoding="utf-8"))
    for item in document["paths"].values():
        for method, operation in item.items():
            if method not in _METHODS:
                continue
            for status, detail in _TRANSPORT_ERRORS.items():
                response = {
                    "description": detail,
                    "content": {"application/json": {"schema": {
                        "type": "object", "required": ["detail"],
                        "properties": {"detail": {"type": "string"}},
                    }}},
                }
                # Preserve backend errors if a future backend uses these codes.
                existing = operation.setdefault("responses", {}).get(str(status))
                if existing is None:
                    operation["responses"][str(status)] = response
                else:
                    existing["description"] = existing.get("description", "") + " Adapter transport error: " + detail
                    schema = existing.setdefault("content", {}).setdefault("application/json", {}).get("schema")
                    transport_schema = response["content"]["application/json"]["schema"]
                    existing["content"]["application/json"]["schema"] = (
                        {"anyOf": [schema, transport_schema]} if schema else transport_schema
                    )
    document["servers"] = [{"url": "/"}]
    return document


class _UpstreamResponse(StreamingResponse):
    """Always release the upstream connection, including client disconnects."""

    def __init__(self, upstream: httpx.Response) -> None:
        super().__init__(upstream.aiter_raw(), status_code=upstream.status_code)
        self.upstream = upstream
        self.raw_headers = [
            (key, value) for key, value in upstream.headers.raw
            if key.lower() in _RESPONSE_HEADERS
        ]

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        try:
            await super().__call__(scope, receive, send)
        finally:
            await self.upstream.aclose()


def create_app(backend_url: str, *, transport: httpx.AsyncBaseTransport | None = None) -> FastAPI:
    """Create an adapter with one fixed backend and a lifespan-owned client.

    ``transport`` is an explicit injection point for isolated adapter tests.
    There is no automatic retry, proxy discovery, redirect following, or
    application execution deadline. Rust retains its own body-size limits.
    """
    backend = backend_origin(backend_url)
    document = _contract()

    @asynccontextmanager
    async def lifespan(app: FastAPI):
        async with httpx.AsyncClient(
            transport=transport or httpx.AsyncHTTPTransport(retries=0, trust_env=False),
            trust_env=False, follow_redirects=False, timeout=None,
        ) as client:
            app.state.backend_client = client
            yield

    app = FastAPI(
        title=document.get("info", {}).get("title", "Trackr"),
        lifespan=lifespan, docs_url="/docs", redoc_url=None,
        swagger_ui_oauth2_redirect_url=None, redirect_slashes=False,
    )
    app.add_middleware(_Boundary)

    async def forward(request: Request):
        raw_path = request.scope.get("raw_path", request.url.path.encode("utf-8"))
        query = request.scope.get("query_string", b"")
        # Never join a user-controlled URL: only replace the fixed origin's
        # path/query components. Routing and the boundary reject proxy targets.
        url = backend.copy_with(raw_path=raw_path + (b"?" + query if query else b""))
        headers = [(key, value) for key, value in request.scope["headers"] if key.lower() in _REQUEST_HEADERS]
        headers.append((b"accept-encoding", b"identity"))
        if request.method in _MUTATIONS and "origin" in request.headers:
            headers.append((b"origin", str(backend).rstrip("/").encode("ascii")))
        while True:
            first = await request.receive()
            if first["type"] == "http.disconnect":
                raise ClientDisconnect()
            chunk = first.get("body", b"")
            if chunk or not first.get("more_body", False):
                break
        if first.get("more_body", False):
            async def remaining_body():
                if chunk:
                    yield chunk
                async for part in request.stream():
                    yield part

            content = remaining_body()
        else:
            # ASGI delivered the complete body. Use its actual length, not a
            # client header or new chunked framing requiring a trailing write
            # after Rust can already have rejected the request.
            content = chunk or None
        # Construct Request directly: AsyncClient.build_request would merge its
        # cookie jar, inadvertently replaying cookies received from the backend.
        upstream_request = httpx.Request(request.method, url, headers=headers, content=content)
        client = request.app.state.backend_client
        try:
            upstream = await client.send(upstream_request, stream=True)
        except httpx.TimeoutException:
            return _error(504, _TRANSPORT_ERRORS[504])
        except httpx.TransportError:
            return _error(502, _TRANSPORT_ERRORS[502])

        # Never instruct a downstream client to replay a private credential
        # at a redirect target, even if the upstream is misconfigured.
        if request.scope["route"].path in {"/api/tasks/{id}/context", "/api/tasks/{id}/context-draft"} and upstream.is_redirect:
            await upstream.aclose()
            return _error(502, "Context read refused an upstream redirect.")

        return _UpstreamResponse(upstream)

    for path, item in document["paths"].items():
        if not path.startswith("/api/") or "?" in path or "#" in path:
            raise ValueError(f"Invalid packaged API path: {path}")
        methods = {method.upper() for method in item if method in _METHODS}
        if "GET" in methods:
            methods.add("HEAD")  # Axum serves HEAD through each GET handler.
        if methods:
            app.add_api_route(path, forward, methods=sorted(methods), include_in_schema=False, response_model=None)
    app.add_api_route("/", forward, methods=["GET", "HEAD"], include_in_schema=False)
    app.add_api_route("/static", forward, methods=["GET", "HEAD"], include_in_schema=False)
    app.add_api_route("/static/{asset:path}", forward, methods=["GET", "HEAD"], include_in_schema=False)
    # FastAPI's schema cache can be invalidated by route-version bookkeeping.
    # The Rust document is authoritative, not a schema of the raw transport.
    app.openapi = lambda: document
    return app
