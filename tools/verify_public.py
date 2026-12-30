"""Verify a clean, disposable Trackr public source tree on Linux x86_64.

Run with python3 -B tools/verify_public.py from the root. Use a trusted,
unprivileged runner with no live workloads or credentials. The full check
executes the sources and needs space for both build profiles under TMPDIR.
It neither installs the application nor grants permission to publish it.
"""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import posixpath
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from urllib.parse import unquote, urlsplit

if __package__:
    from .release_audit import audit
else:
    from release_audit import audit


ROOT = Path(__file__).resolve().parents[1]
CRATES = ("rust", "agent_tools")
SCREENSHOTS = {
    "assets/screenshots/trackr-graph.png": "c4685e86606dc66b8c385e1418f6899f0df056669fc82f2175020f9a69811388",
    "assets/screenshots/trackr-kanban.png": "825e38b33642795ce0d0e04cc88f8535b7983acff1eb88f769bd4275f89d941d",
}
# Pin the reviewed JSON, not just the digests the patch supplier declares.
# These cover upstream revisions, patch order, file witnesses and build inputs.
MANIFESTS = {
    "native/herdr-workspace.json": "ff37e86946bbd4ac7a4b2d0018b1399ad1b3b68272cabdd12e69f8ea65e09859",
    "native/omp-afk-base.json": "0d3cea520498dbc53fb6311208074eb5352c1bdff84550e4bd6287ab265dc460",
    "native/omp-codex-defaults.json": "833219b97bb1412d178e6d9c84f6555ac8783332aaa42175cdea2eef451edb70",
    "native/omp-integrated.json": "aba28e8e94f9134f9903335bc3042da72343ce258acceaf9daa778426174208c",
    "native/omp-todo.json": "e232331f3fa9172a89149e2b19352a09920ff8a413b6544f46620ec03bdddaef",
}
REQUIRED_CONTRACTS = {
    "tools/tests/test_release_audit.py", "tools/tests/test_portable_release.py",
    "tools/tests/test_verify_public.py", "tests/test_fastapi_adapter.py",
    "rust/tests/runtime_contract.rs", "rust/tests/steering_dom_contract.js",
    "trackr_fastapi/openapi.json",
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique_object(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate JSON key")
    return result


def canonical(document):
    # Unlike Python object equality, distinguish JSON true/false from 1/0.
    return json.dumps(document, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def check_layout(root, expected):
    """Compare all files, including ignored ones, to the audit's public selection."""
    missing = set(expected)
    directories = {parent for name in expected for parent in (root / name).parents}

    def visit(directory):
        for path in directory.iterdir():
            name = path.relative_to(root).as_posix()
            require(not path.is_symlink(), f"symlink in source tree: {name}")
            if path.is_dir():
                if name != ".git":
                    require(path in directories, f"unexpected directory in public tree: {name}")
                    visit(path)
            else:
                require(name in missing and path.is_file() and path.stat().st_nlink == 1,
                        f"unexpected or unsafe file in public tree: {name}")
                missing.remove(name)

    visit(root)
    require(not missing, f"missing public files: {sorted(missing)}")


def check_companions(root, hashes):
    manifests = {}
    for path, digest in MANIFESTS.items():
        data = json.loads((root / path).read_bytes(), object_pairs_hook=unique_object)
        require(hashlib.sha256(canonical(data)).hexdigest() == digest,
                f"companion manifest changed; review its inputs and build witnesses: {path}")
        manifests[path] = data
    check_patches(manifests, hashes)


def check_patches(manifests, hashes):
    herdr = manifests["native/herdr-workspace.json"]
    omp = manifests["native/omp-integrated.json"]
    guards = herdr["guard_overlay"]
    require(guards["apply_after"] == herdr["patch"], "incorrect Herdr patch order")
    patches = {herdr["patch"]: herdr["patch_sha256"], guards["path"]: guards["sha256"]}
    for entry in omp["patch_order"] + omp["historical_18_2_6"]["patch_order"]:
        path = entry["path"]
        require(path not in patches, f"duplicate patch: {path}")
        if "manifest" in entry:
            require(manifests[entry["manifest"]]["patch_sha256"] == entry["sha256"],
                    f"conflicting patch witnesses: {path}")
        patches[path] = entry["sha256"]
    native = {p for p in hashes if p.startswith("native/") and p.endswith((".json", ".patch"))}
    require(native == manifests.keys() | patches.keys(), "unexpected or missing companion inputs")
    for path, digest in patches.items():
        require(hashes[path] == digest, f"companion patch checksum mismatch: {path}")


def check_cargo(root):
    # The source audit checked the complete file list and hashes in each crate.
    # Tie package identities to both locks, including non-host platforms.
    packages = {}
    for directory in (root / "vendor").iterdir():
        package = tomllib.loads((directory / "Cargo.toml").read_text())["package"]
        key = (package["name"], package["version"])
        require(key not in packages, f"duplicate vendor package: {key}")
        packages[key] = json.loads((directory / ".cargo-checksum.json").read_bytes())["package"]
    for crate in CRATES:
        manifest = tomllib.loads((root / crate / "Cargo.toml").read_text())
        require(manifest["features"]["default"] == [], f"non-public default features: {crate}")
        if crate == "agent_tools":
            require(manifest["dependencies"]["herdr-trackr"]["default-features"] is False,
                    "client must disable backend default features")
        lock = tomllib.loads((root / crate / "Cargo.lock").read_text())
        for package in lock["package"]:
            if "source" in package:
                key = (package["name"], package["version"])
                require(packages.get(key) == package["checksum"],
                        f"{crate}/Cargo.lock missing or mismatched vendor package: {key}")


# Repository docs use inline Markdown links/images, reference definitions,
# HTML links and code spans for local documents and evidence paths.
LINK = re.compile(
    r'''(?:\]\(\s*|^ {0,3}\[[^\]\n]+\]:\s*|\b(?:href|src)=["'])(?:<([^>]+)>|([^\s)"']+))''', re.M
)
CODE_PATH = re.compile(r"`([^`\s]+\.md|verification/[^`\s]+)`")


def check_docs(root, files):
    documents = {p: (root / p).read_text() for p in files
                 if p.endswith(".md") and not p.startswith("vendor/")}
    anchors = {}
    for path, text in documents.items():
        ids = set()
        for heading in re.findall(r"^#{1,6}\s+(.+)$", text, re.M):
            base = re.sub(r"[^\w -]", "", heading.lower().strip()).replace(" ", "-")
            slug = base
            index = 0
            while slug in ids:
                index += 1
                slug = f"{base}-{index}"
            ids.add(slug)
        anchors[path] = ids
    for path, text in documents.items():
        targets = [a or b for a, b in LINK.findall(text)] + CODE_PATH.findall(text)
        for target in targets:
            url = urlsplit(target)
            if url.scheme in {"http", "https", "mailto"}:
                continue  # No remote lookups in the release check.
            name = posixpath.normpath(posixpath.join(posixpath.dirname(path), unquote(url.path))) if url.path else path
            require(not url.scheme and not url.netloc and name in files,
                    f"{path}: missing or invalid local reference: {target}")
            if url.fragment and name in anchors:
                require(unquote(url.fragment) in anchors[name], f"{path}: missing heading: {target}")


def verify_sources(root):
    report = audit(root)
    require(report["audit_passed"], f"source audit findings: {report['findings']}")
    hashes = {entry["path"]: entry["sha256"] for entry in report["files"]}
    files = hashes.keys() | SCREENSHOTS.keys()
    check_layout(root, files)
    require(REQUIRED_CONTRACTS <= files, f"missing verification inputs: {sorted(REQUIRED_CONTRACTS - files)}")
    for path, digest in SCREENSHOTS.items():
        require(hashlib.sha256((root / path).read_bytes()).hexdigest() == digest, f"unexpected screenshot: {path}")
    check_companions(root, hashes)
    check_cargo(root)
    check_docs(root, files)
    print(f"Source checks passed: {len(files)} files; audit inventory {report['inventory_sha256']}", flush=True)


def run(command, env, *, capture=False):
    print("+", *command, flush=True)
    return subprocess.run(command, cwd=ROOT, env=env, check=True,
                          stdout=subprocess.PIPE if capture else None).stdout


def prerequisites(env):
    require(platform.system() == "Linux" and platform.machine() == "x86_64" and os.getuid() != 0,
            "use a non-root Linux x86_64 runner with unprivileged user namespaces")
    tools = ("cargo", "rustc", "cc", "pkg-config", "node", "omp", "bwrap", "/usr/bin/openssl", "/usr/bin/python3")
    missing = [tool for tool in tools if not shutil.which(tool, path=env["PATH"])]
    missing += [name for name in ("fastapi", "httpx", "uvicorn") if importlib.util.find_spec(name) is None]
    require(not missing, "missing prerequisites: " + ", ".join(missing))
    run(["pkg-config", "--print-errors", "--exists", "libsystemd", "libpng16"], env)
    run(["node", "-e", "if (parseInt(process.versions.node) < 22) throw Error('Node 22+ required')"], env)
    # The Rust extension tests launch real OMP and use its embedded Bun; a
    # separate bun executable is neither required nor a substitute for OMP.
    run(["omp", "-e", "console.log(Bun.version)"], dict(env, BUN_BE_BUN="1"))
    print("Herdr: Rust tests use isolated protocol fixtures; real-server smoke is separate.", flush=True)


def verify_build(work):
    # Keep the runner's toolchain, not its agent settings, credentials or sockets.
    inherited = (
        "PATH", "RUSTUP_TOOLCHAIN", "CARGO_BUILD_JOBS", "PKG_CONFIG_PATH",
        "TRACKR_PORTABLE_TEST_BIN_DIR", "TRACKR_PORTABLE_TEST_NOTICES", "TRACKR_PORTABLE_TEST_REVIEW",
    )
    env = {key: os.environ[key] for key in inherited if key in os.environ}
    env.update(HOME=str(work), LANG="C.UTF-8", CARGO_TARGET_DIR=str(work / "target"),
               RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
    prerequisites(env)
    if not env.get("TRACKR_PORTABLE_TEST_BIN_DIR"):
        print("NOT RUN: optional signed-bundle lifecycle needs reviewed binaries, notices and review. "
              "Namespace and archive protocol tests remain mandatory.", flush=True)
    for suite in ("tools/tests", "tests"):
        run([sys.executable, "-B", "-m", "unittest", "discover", "-v", "-s", suite], env)
    run(["node", "rust/tests/steering_dom_contract.js"], env)
    for crate in CRATES:
        flags = ["--locked", "--offline", "--manifest-path", f"{crate}/Cargo.toml"]
        run(["cargo", "check", *flags, "--all-targets"], env)
        flags.append("--no-default-features")
        run(["cargo", "check", *flags, "--all-targets"], env)
        run(["cargo", "test", *flags, "--all-targets", "--", "--test-threads=1"], env)
        run(["cargo", "build", *flags, "--release", "--bins"], env)
    generated = run(["cargo", "run", "--locked", "--offline", "--no-default-features",
                     "--manifest-path", "rust/Cargo.toml", "--features", "openapi",
                     "--bin", "herdr-trackr-openapi"], env, capture=True)
    packaged = (ROOT / "trackr_fastapi/openapi.json").read_bytes()
    require(canonical(json.loads(generated, object_pairs_hook=unique_object)) ==
            canonical(json.loads(packaged, object_pairs_hook=unique_object)), "packaged OpenAPI differs from Rust")
    print("Public build, regression suites and OpenAPI comparison completed; see test logs for skips.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-only", action="store_true", help="static checks only; no build or test results")
    args = parser.parse_args()
    try:
        verify_sources(ROOT)
        if not args.source_only:
            require(not Path(tempfile.gettempdir()).resolve().is_relative_to(ROOT), "set TMPDIR outside the source tree")
            with tempfile.TemporaryDirectory(prefix="trackr-check-") as directory:
                verify_build(Path(directory))
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        print(f"Public verification failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
