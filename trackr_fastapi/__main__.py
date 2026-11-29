"""Command-line entrypoint for the explicitly configured loopback adapter."""

import argparse

import uvicorn

from .app import backend_origin, create_app, listen_address


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="trackr-fastapi",
        description="Expose the existing Rust backend through FastAPI; both endpoints must be explicit loopback addresses.",
    )
    parser.add_argument(
        "--backend-url", required=True,
        help="Rust HTTP origin, e.g. http://127.0.0.1:18002 (no path, credentials, query, or fragment)",
    )
    parser.add_argument(
        "--listen", required=True,
        help="loopback adapter bind address, e.g. 127.0.0.1:18004 or [::1]:18004; unauthenticated, for trusted single-user hosts only",
    )
    args = parser.parse_args()
    try:
        backend = backend_origin(args.backend_url)
        host, port = listen_address(args.listen)
        if backend.host == host and (backend.port or 80) == port:
            raise ValueError("backend and listen endpoints must differ")
    except ValueError as exc:
        parser.error(str(exc))
    uvicorn.run(
        create_app(args.backend_url), host=host, port=port,
        proxy_headers=False, forwarded_allow_ips="", server_header=False,
    )


if __name__ == "__main__":
    main()
