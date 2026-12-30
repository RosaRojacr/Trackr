"""Read-only Linux source-publication audit; never archives, uploads or approves a release."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat


# Literal updater input contract. Installed updaters read these assignments
# without executing this file. audit() applies the separate public boundary.
REQUIRED_FILES = (
    ".cargo/config.toml",
    ".gitignore",
    ".python-version",
    "pyproject.toml",
    "uv.lock",
    "README.md",
    "NOTICE.md",
    "CHANGELOG.md",
    "rust/Cargo.toml",
    "rust/Cargo.lock",
    "rust/assets/trace_helper_agent_context.txt",
    "rust/assets/trace_helper_commands.md",
    "rust/assets/trace_helper_prompts.txt",
    "rust/assets/trace_helper_vpn.py",
    "rust/tests/trace_helper_vpn_state.py",
    "agent_tools/Cargo.toml",
    "agent_tools/Cargo.lock",
    "native/herdr-workspace.json",
    "native/herdr-workspace.patch",
    "native/herdr-native-guards.patch",
    "native/omp-integrated.json",
    "native/omp-integrated-18.22.1.patch",
    "native/omp-context-18.22.1.patch",
    "native/LICENSE-Herdr",
    "native/LICENSE-OMP",
    "DESIGN.md",
    "IMPLEMENTATION_PLAN.md",
    "RENDERING_PERFORMANCE_DESIGN.md",
)
SOURCE_TREES = {
    "rust/src": (".rs",),
    "rust/assets": (".ts",),
    "rust/static": (".html", ".js", ".css"),
    "rust/tests": (".rs", ".js"),
    "rust/examples": (".json",),
    "agent_tools/src": (".rs", ".py"),
    "agent_tools/examples": (".json", ".md"),
    "trackr_fastapi": (".py", ".json"),
    "tests": (".py",),
    "tools": (".py",),
    "native": (".json", ".patch"),
}
# Git and promotion snapshots contain files, not empty optional directories.
OPTIONAL_SOURCE_TREES = ("rust/examples",)
FIRST_PARTY_EXCLUDED_DIRS = (
    ".git", ".local", ".recovery-work", "__pycache__", "target", "build", "dist",
    "verification", "saves",
)
README_FILES = ("README.md", "README.rst", "README.txt", "README")
LICENSE_FILES = (
    "LICENSE",
    "LICENSE.md",
    "LICENSE.txt",
    "COPYING",
    "COPYING.md",
    "COPYING.txt",
)
OPTIONAL_FILES = (
    README_FILES
    + LICENSE_FILES
    + ("NOTICE", "TRACKR-TECHNICAL-GUIDE.md", "agent_tools/README.md", "assets/screenshots/trackr-context.png")
)
# Older public parents lack this README image. Only the reviewed bytes may
# enter the source inventory; never walk a directory of local captures.
README_IMAGE_SHA256 = {
    "assets/screenshots/trackr-context.png": "334a25171dafe44dd5503a09d930e617d80fce7c5a7907f2f9854bed04af9a69",
}
# Root license texts for the pinned native upstreams, not Trackr license terms.
COMPANION_LICENSE_SHA256 = {
    "native/LICENSE-Herdr": "c71d239df91726fc519c6eb72d318ec65820627232b2f796219e87dcf35d0ab4",
    "native/LICENSE-OMP": "16c45f9d667442781f03fa198914cc39abcaa48ec5ed8f644643e554ca2fbf63",
}
PUBLIC_EXCLUDED_FILES = frozenset({
    "DESIGN.md",
    "agent_tools/README.md",
    "agent_tools/examples/README.md",
    # Experimental follow-on; the public native manifest keeps the base build.
    "native/omp-context-18.22.1.patch",
    # The workstation updater is not part of the portable application.
    "agent_tools/src/bin/trackr-promote.rs",
    "agent_tools/src/goal_loop.py",
    "rust/src/bin/trackr-retry.rs",
    "agent_tools/src/promotion.py",
    "agent_tools/src/promotion_public.py",
    "agent_tools/src/promotion_git.py",
    "tools/tests/test_promotion.py",
    "tools/tests/test_promotion_public.py",
    "tools/tests/test_promotion_git.py",
    "agent_tools/src/bin/trace-helper-cli.rs",
    "rust/assets/diff_crop.ts",
    "rust/assets/omp_trace_helper.ts",
    "rust/assets/trace_helper_agent_context.txt",
    "rust/assets/trace_helper_commands.md",
    "rust/assets/trace_helper_connector.ts",
    "rust/assets/trace_helper_prompts.txt",
    "rust/assets/trace_helper_vpn.py",
    "rust/assets/screenshot_sources.ts",
    "rust/assets/worksheet_audit.ts",
    "rust/src/bin/trace-helper.rs",
    "rust/src/bin/tui/review.rs",
    "rust/src/bin/tui/review_evidence.rs",
    "rust/src/bin/tui/review_handshake.rs",
    "rust/src/bin/tui/review_login.rs",
    "rust/src/bin/tui/review_rationale.rs",
    "rust/src/bin/tui/review_reset.rs",
    "rust/src/bin/tui/review_todo.rs",
    "rust/src/review_dashboard.rs",
    "rust/src/trace_control.rs",
    "rust/src/trace_evidence.rs",
    "rust/src/trace_runtime.rs",
    "rust/tests/diff_crop_contract.js",
    "rust/tests/trace_helper_connector_contract.js",
    "rust/tests/trace_helper_vpn_state.py",
    "rust/tests/worksheet_audit_contract.js",
})
PUBLIC_EXCLUDED_TREES = ("agent_tools/src/bin/trace_helper", "rust/src/review_dashboard")


def _private_source(relative: str) -> bool:
    return relative in PUBLIC_EXCLUDED_FILES or any(
        relative == tree or relative.startswith(tree + "/")
        for tree in PUBLIC_EXCLUDED_TREES
    )


EXCLUDED = (
    ".git",
    ".local",
    ".recovery-work",
    "verification",
    "saves",
    "rust/saves",
    "target",
    "rust/target",
    "agent_tools/target",
    "build",
    "dist",
    "task_tracker",
    "hello_world.py",
    "local instruction files",
    "first-party local state directories and .gitkeep (vendor is unfiltered)",
)
PATTERNS = {
    "private-key-marker": re.compile(rb"-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----"),
    "credential-like-token": re.compile(
        rb"\b(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{50,255}"
        rb"|sk-(?:proj-|ant-)?[A-Za-z0-9_-]{32,255}|(?:AKIA|ASIA)[A-Z0-9]{16})\b"
    ),
    "machine-local-path": re.compile(rb"/(?:home|Users)/[^/\s\"'<>]+/|/mnt/(?:games)/"),
}

UPSTREAM_FIXTURE_PATH = "native/herdr-workspace.patch"
UPSTREAM_FIXTURE_MANIFEST = "native/herdr-workspace.json"
UPSTREAM_FIXTURE_ARCHIVE_SHA256 = "47bdb0753beb8a6b157cf2fec26fbe6b787f85ffea0dde579b0001d6cd663572"
UPSTREAM_FIXTURE_PATCH_SHA256 = "9a96c7b5f891b0e080d89cd73dfe760173ee455811ccc25b1c508a6593ab0ee0"
UPSTREAM_FIXTURE_TOKEN = b"/home/" + b"can/Projects/herdr"
UPSTREAM_FIXTURE_LINE_PREFIX = b"                 identity_cwd: PathBuf::from(\""
UPSTREAM_FIXTURE_LINE_SUFFIX = b"\"),"
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC


def _open_beneath(root_fd: int, relative: str, *, directory: bool = False) -> int:
    """Anchor every component; neither source symlinks nor FIFOs are readable inputs."""
    path = PurePosixPath(relative)
    if path.is_absolute() or not path.parts or ".." in path.parts or "\\" in relative:
        raise ValueError("Invalid relative input path")
    parent = os.dup(root_fd)
    try:
        for part in path.parts[:-1]:
            child = os.open(part, DIRECTORY_FLAGS, dir_fd=parent)
            os.close(parent)
            parent = child
        return os.open(
            path.parts[-1], DIRECTORY_FLAGS if directory else FILE_FLAGS, dir_fd=parent
        )
    finally:
        os.close(parent)


def _read_beneath(root_fd: int, relative: str) -> bytes:
    with os.fdopen(_open_beneath(root_fd, relative), "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            raise ValueError("Input is not a regular file")
        return source.read()


def _classify_upstream_fixture(
    root_fd: int, relative: str, data: bytes
) -> tuple[bytes, dict | None]:
    if relative != UPSTREAM_FIXTURE_PATH:
        return data, None
    try:
        manifest = json.loads(_read_beneath(root_fd, UPSTREAM_FIXTURE_MANIFEST))
    except (OSError, ValueError, TypeError):
        return data, None
    if (
        not isinstance(manifest, dict)
        or manifest.get("base_version") != "0.8.0"
        or manifest.get("base_archive_sha256") != UPSTREAM_FIXTURE_ARCHIVE_SHA256
        or manifest.get("patch_sha256") != UPSTREAM_FIXTURE_PATCH_SHA256
        or hashlib.sha256(data).hexdigest() != UPSTREAM_FIXTURE_PATCH_SHA256
    ):
        return data, None
    matches = list(re.finditer(re.escape(UPSTREAM_FIXTURE_TOKEN), data))
    if len(matches) != 1:
        return data, None
    match = matches[0]
    line_start = data.rfind(b"\n", 0, match.start()) + 1
    line_end = data.find(b"\n", match.end())
    if line_end < 0 or data[line_start:line_end] != (
        UPSTREAM_FIXTURE_LINE_PREFIX
        + UPSTREAM_FIXTURE_TOKEN
        + UPSTREAM_FIXTURE_LINE_SUFFIX
    ):
        return data, None
    line = data.count(b"\n", 0, match.start()) + 1
    scrubbed = (
        data[: match.start()]
        + b"[classified upstream source fixture]"
        + data[match.end() :]
    )
    return scrubbed, {
        "code": "upstream-source-fixture",
        "path": relative,
        "line": line,
        "reason": "Unique unchanged context for the SHA-pinned Herdr v0.8.0 test fixture",
    }


def _walk(
    directory_fd: int, prefix: str, findings: list[dict], exclude: tuple[str, ...] = (),
    *, public: bool = False,
):
    for name in sorted(os.listdir(directory_fd)):
        if name in exclude:
            continue
        relative = prefix + "/" + name
        if public and _private_source(relative):
            continue
        try:
            mode = os.stat(name, dir_fd=directory_fd, follow_symlinks=False).st_mode
            if stat.S_ISLNK(mode):
                findings.append({"code": "unsafe-input", "path": relative})
            elif stat.S_ISDIR(mode):
                child = os.open(name, DIRECTORY_FLAGS, dir_fd=directory_fd)
                try:
                    yield from _walk(child, relative, findings, exclude, public=public)
                finally:
                    os.close(child)
            else:
                yield relative
        except OSError:
            findings.append({"code": "unreadable-input", "path": relative})


def audit(root: Path) -> dict:
    findings = []
    classified_paths = []
    inventory = {}
    vendor_packages = 0
    public_required = tuple(name for name in REQUIRED_FILES if not _private_source(name))
    root_fd = os.open(root, DIRECTORY_FLAGS)
    try:

        def inspect(relative: str, *, scan: bool = True):
            try:
                data = _read_beneath(root_fd, relative)
            except (OSError, ValueError):
                findings.append(
                    {"code": "unsafe-or-unreadable-input", "path": relative}
                )
                return None
            inventory[relative] = {
                "path": relative,
                "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest(),
            }
            if scan:
                try:
                    data.decode("utf-8")
                    if b"\0" in data:
                        raise ValueError("Binary source input")
                except (UnicodeError, ValueError):
                    findings.append({"code": "non-text-source-input", "path": relative})
                scan_data, classified = _classify_upstream_fixture(
                    root_fd, relative, data
                )
                if classified is not None:
                    classified_paths.append(classified)
                for code, pattern in PATTERNS.items():
                    lines = {
                        scan_data.count(b"\n", 0, match.start()) + 1
                        for match in pattern.finditer(scan_data)
                    }
                    findings.extend(
                        {"code": code, "path": relative, "line": line}
                        for line in sorted(lines)
                    )
            return data

        for relative in public_required:
            inspect(relative)
        for path, expected in COMPANION_LICENSE_SHA256.items():
            if path in inventory and inventory[path]["sha256"] != expected:
                findings.append({"code": "companion-license-mismatch", "path": path})
        for relative in OPTIONAL_FILES:
            if relative in public_required or _private_source(relative):
                continue
            try:
                descriptor = _open_beneath(root_fd, relative)
            except FileNotFoundError:
                continue
            except (OSError, ValueError):
                findings.append(
                    {"code": "unsafe-or-unreadable-input", "path": relative}
                )
            else:
                os.close(descriptor)
                if relative in README_IMAGE_SHA256:
                    if (inspect(relative, scan=False) is not None
                            and inventory[relative]["sha256"] != README_IMAGE_SHA256[relative]):
                        findings.append({"code": "readme-image-mismatch", "path": relative})
                else:
                    inspect(relative)
        if not any(
            path in inventory and inventory[path]["bytes"] for path in README_FILES
        ):
            findings.append({"code": "missing-project-readme", "path": "README"})
        if not any(
            path in inventory and inventory[path]["bytes"] for path in LICENSE_FILES
        ):
            findings.append({"code": "missing-project-license", "path": "LICENSE"})

        for prefix, suffixes in SOURCE_TREES.items():
            try:
                descriptor = _open_beneath(root_fd, prefix, directory=True)
                try:
                    for relative in _walk(
                        descriptor, prefix, findings, FIRST_PARTY_EXCLUDED_DIRS + (".gitkeep",),
                        public=True,
                    ):
                        if relative in public_required:
                            continue  # Already inspected by its exact path.
                        if PurePosixPath(relative).suffix not in suffixes:
                            findings.append(
                                {"code": "unexpected-source-file", "path": relative}
                            )
                        else:
                            inspect(relative)
                finally:
                    os.close(descriptor)
            except FileNotFoundError:
                if prefix not in OPTIONAL_SOURCE_TREES:
                    findings.append({"code": "unsafe-or-unreadable-input", "path": prefix})
            except (OSError, ValueError):
                findings.append({"code": "unsafe-or-unreadable-input", "path": prefix})

        try:
            vendor_fd = _open_beneath(root_fd, "vendor", directory=True)
        except (OSError, ValueError):
            findings.append({"code": "missing-or-unsafe-vendor", "path": "vendor"})
        else:
            try:
                with os.scandir(vendor_fd) as entries:
                    crates = sorted(entries, key=lambda entry: entry.name)
                for crate in crates:
                    prefix = "vendor/" + crate.name
                    try:
                        descriptor = _open_beneath(root_fd, prefix, directory=True)
                    except (OSError, ValueError):
                        findings.append({"code": "unsafe-vendor-entry", "path": prefix})
                        continue
                    try:
                        actual = set(_walk(descriptor, prefix, findings))
                    finally:
                        os.close(descriptor)
                    manifest_path = prefix + "/.cargo-checksum.json"
                    data = inspect(manifest_path, scan=False)
                    try:
                        witness = json.loads(data) if data is not None else None
                        if not isinstance(witness, dict) or not isinstance(
                            witness.get("files"), dict
                        ):
                            raise ValueError("Invalid vendor witness")
                        expected = witness["files"]
                        if (
                            "Cargo.toml" not in expected
                            or not isinstance(witness.get("package"), str)
                            or not re.fullmatch(r"[0-9a-f]{64}", witness["package"])
                        ):
                            raise ValueError("Missing vendor package identity")
                        if not all(
                            isinstance(name, str)
                            and name
                            and name != ".cargo-checksum.json"
                            and not name.startswith("/")
                            and ".." not in PurePosixPath(name).parts
                            and "\\" not in name
                            and isinstance(digest, str)
                            and re.fullmatch(r"[0-9a-f]{64}", digest)
                            for name, digest in expected.items()
                        ):
                            raise ValueError("Invalid vendor file witness")
                    except (ValueError, TypeError):
                        findings.append(
                            {"code": "invalid-vendor-checksum", "path": manifest_path}
                        )
                        continue
                    vendor_packages += 1
                    declared = {
                        prefix + "/" + name: digest for name, digest in expected.items()
                    }
                    for relative in sorted(actual - {manifest_path}):
                        if relative not in declared:
                            findings.append(
                                {"code": "unlisted-vendor-file", "path": relative}
                            )
                            continue
                        if (
                            inspect(relative, scan=False) is not None
                            and inventory[relative]["sha256"] != declared[relative]
                        ):
                            findings.append(
                                {"code": "vendor-checksum-mismatch", "path": relative}
                            )
                    for relative in sorted(declared.keys() - actual):
                        findings.append(
                            {"code": "missing-vendor-file", "path": relative}
                        )
                if not crates:
                    findings.append({"code": "empty-vendor", "path": "vendor"})
            finally:
                os.close(vendor_fd)
    finally:
        os.close(root_fd)
    files = sorted(inventory.values(), key=lambda item: item["path"])
    findings.sort(key=lambda item: (item["path"], item.get("line", 0), item["code"]))
    classified_paths.sort(key=lambda item: (item["path"], item["line"], item["code"]))
    return {
        "policy_version": 8,
        "scope": "Static public-source membership and findings only; does not establish buildability, exhaustive secret detection or release approval",
        "audit_passed": not findings,
        "release_approved": False,
        "public_export_ready": False,
        "policy": {
            "required_files": public_required,
            "private_promotion_required_files": REQUIRED_FILES,
            "public_excluded_files": sorted(PUBLIC_EXCLUDED_FILES),
            "public_excluded_trees": PUBLIC_EXCLUDED_TREES,
            "source_trees": SOURCE_TREES,
            "optional_source_trees": OPTIONAL_SOURCE_TREES,
            "first_party_excluded_dirs": FIRST_PARTY_EXCLUDED_DIRS,
            "excluded": EXCLUDED,
            "classified_fixture_rule": "Only the exact recorded SHA-pinned Herdr v0.8.0 patch and its unique unchanged upstream test-fixture line are reported separately; invalid provenance, changed patch bytes, additions/removals, or duplicate occurrences remain blocking findings.",
        },
        "summary": {
            "files": len(files),
            "bytes": sum(item["bytes"] for item in files),
            "vendor_packages": vendor_packages,
            "findings": dict(
                sorted(Counter(item["code"] for item in findings).items())
            ),
        },
        "inventory_sha256": hashlib.sha256(
            json.dumps(files, sort_keys=True, separators=(",", ":")).encode()
        ).hexdigest(),
        "findings": findings,
        "classified_paths": classified_paths,
        "files": files,
    }


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path("."),
        help="Trackr source directory (not a runtime directory)",
    )
    args = parser.parse_args()
    try:
        report = audit(args.root)
    except OSError:
        parser.error("Cannot read source root as a non-symlink directory")
    print(json.dumps(report, indent=2))
    return 0 if report["audit_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
