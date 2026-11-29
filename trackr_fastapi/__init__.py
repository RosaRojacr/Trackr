"""FastAPI transport for the authoritative Trackr Rust service."""

from .app import create_app

__all__ = ["create_app"]
