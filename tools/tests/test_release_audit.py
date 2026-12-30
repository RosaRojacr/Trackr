"""Publication boundaries: no private-state reads, no secret echoes, exact vendor witnesses."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from tools.release_audit import COMPANION_LICENSE_SHA256, REQUIRED_FILES, SOURCE_TREES, audit


class PublicationAuditFixture(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        for relative in REQUIRED_FILES:
            self.put(relative, "test-only publication fixture\n")
        for relative in COMPANION_LICENSE_SHA256:
            self.put(relative, (Path(__file__).parents[2] / relative).read_bytes())
        for relative in SOURCE_TREES:
            (self.root / relative).mkdir(parents=True, exist_ok=True)
        self.put("README.md", "Test-only overview\n")
        self.put("LICENSE", "Test-only license-presence fixture; not a license grant\n")
        self.put("rust/src/lib.rs", "// public source\n")
        self.vendor = self.root / "vendor/example"
        contents = {
            "Cargo.toml": b'[package]\nname="example"\nversion="0.0.0"\n',
            "src/lib.rs": b"// vendor source\n",
            "tests/.gitkeep": b"",
        }
        for relative, data in contents.items():
            self.put("vendor/example/" + relative, data)
        self.witness = {
            "package": "0" * 64,
            "files": {
                relative: hashlib.sha256(data).hexdigest()
                for relative, data in contents.items()
            },
        }
        self.put("vendor/example/.cargo-checksum.json", json.dumps(self.witness))

    def put(self, relative, data):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data.encode() if isinstance(data, str) else data)
        return path


class PublicationAuditTests(PublicationAuditFixture):
    def test_inventory_is_repeatable_and_tracks_content_without_release_approval(self):
        initial = audit(self.root)
        self.assertTrue(initial["audit_passed"], initial["findings"])
        self.assertFalse(initial["release_approved"])
        self.assertEqual(initial, audit(self.root))
        self.assertIn(
            "vendor/example/tests/.gitkeep",
            {entry["path"] for entry in initial["files"]},
        )
        self.put("rust/src/lib.rs", "// changed public source\n")
        changed = audit(self.root)
        self.assertNotEqual(initial["inventory_sha256"], changed["inventory_sha256"])

    def test_only_the_reviewed_context_image_can_enter_the_public_inventory(self):
        image = "assets/screenshots/trackr-context.png"
        capture = "assets/screenshots/private.png"
        self.put(capture, b"unpublished capture")
        path = self.put(image, (Path(__file__).parents[2] / image).read_bytes())
        report = audit(self.root)
        self.assertTrue(report["audit_passed"], report["findings"])
        files = {entry["path"] for entry in report["files"]}
        self.assertIn(image, files)
        self.assertNotIn(capture, files)
        path.write_bytes(b"replacement capture")
        self.assertIn({"code": "readme-image-mismatch", "path": image}, audit(self.root)["findings"])

    def test_companion_notices_cannot_replace_project_license_or_each_other(self):
        (self.root / "LICENSE").unlink()
        herdr = self.root / "native/LICENSE-Herdr"
        self.put("native/LICENSE-OMP", herdr.read_bytes())
        report = audit(self.root)
        self.assertIn({"code": "missing-project-license", "path": "LICENSE"}, report["findings"])
        self.assertIn({"code": "companion-license-mismatch", "path": "native/LICENSE-OMP"},
                      report["findings"])

    def test_private_runtime_captures_and_inactive_sources_are_not_inputs(self):
        token = "ghp_" + "A" * 36
        excluded = [
            ".local/capture.txt",
            "verification/result.json",
            "saves/project.json",
            "saves-local/project.json",
            "ContextPresets/context.json",
            "CategoryPresets/category.json",
            "agent_tools/src/goal_loop.py",
            "rust/src/bin/trackr-retry.rs",
            "rust/saves/project.json",
            "task_tracker/old.py",
            "tests/__pycache__/private.py",
            "tools/.local/private.py",
            "rust/assets/.recovery-work/inactive.ts",
            "rust/src/verification/local.rs",
            "native/omp-context-18.22.1.patch",
        ]
        for relative in excluded:
            self.put(relative, token)
        report = audit(self.root)
        self.assertTrue(report["audit_passed"], report["findings"])
        self.assertNotIn(token, json.dumps(report))
        self.assertTrue({entry["path"] for entry in report["files"]}.isdisjoint(excluded))

    def test_absent_optional_tree_is_valid_but_unsafe_optional_tree_still_blocks(self):
        path = self.root / "rust/examples"
        path.rmdir()
        self.assertTrue(audit(self.root)["audit_passed"])
        path.symlink_to(self.root / "rust/src", target_is_directory=True)
        self.assertIn({"code": "unsafe-or-unreadable-input", "path": "rust/examples"},
                      audit(self.root)["findings"])

    def test_sensitive_matches_report_locations_never_matched_content(self):
        token = "github_pat_" + "A" * 60
        key_header = "-----BEGIN " + "PRIVATE KEY-----"
        local_path = "/".join(["", "home", "private-fixture-account", "file"])
        self.put(
            "rust/src/sensitive.rs",
            token + "\n" + key_header + "\n" + local_path + "\n",
        )
        report = audit(self.root)
        matches = {
            (item["code"], item["line"])
            for item in report["findings"]
            if item["path"] == "rust/src/sensitive.rs"
        }
        self.assertEqual(
            matches,
            {
                ("credential-like-token", 1),
                ("private-key-marker", 2),
                ("machine-local-path", 3),
            },
        )
        for value in [token, key_header, local_path, "private-fixture-account"]:
            self.assertNotIn(value, json.dumps(report))
        self.assertFalse(report["audit_passed"])

    def test_pinned_upstream_context_is_classified_only_when_unique_and_unchanged(self):
        project_root = Path(__file__).parents[2]
        manifest = json.loads(
            (project_root / "native/herdr-workspace.json").read_text()
        )
        fixture = b"/home/" + b"can/Projects/herdr"
        patch_bytes = (project_root / "native/herdr-workspace.patch").read_bytes()
        fixture_lines = [
            line for line in patch_bytes.splitlines(keepends=True) if fixture in line
        ]
        self.assertEqual(len(fixture_lines), 1)
        fixture_line = fixture_lines[0]
        self.put("native/herdr-workspace.json", json.dumps(manifest))
        patch = self.put("native/herdr-workspace.patch", patch_bytes)

        report = audit(self.root)
        self.assertTrue(report["audit_passed"], report["findings"])
        self.assertFalse(report["release_approved"])
        self.assertEqual(
            report["classified_paths"],
            [
                {
                    "code": "upstream-source-fixture",
                    "path": "native/herdr-workspace.patch",
                    "line": 3748,
                    "reason": "Unique unchanged context for the SHA-pinned Herdr v0.8.0 test fixture",
                }
            ],
        )
        self.assertNotIn(fixture.decode(), json.dumps(report))

        manifest["base_archive_sha256"] = "0" * 64
        self.put("native/herdr-workspace.json", json.dumps(manifest))
        invalid_provenance = audit(self.root)
        self.assertFalse(invalid_provenance["audit_passed"])
        self.assertEqual(invalid_provenance["classified_paths"], [])
        self.assertIn(
            {
                "code": "machine-local-path",
                "path": "native/herdr-workspace.patch",
                "line": 3748,
            },
            invalid_provenance["findings"],
        )

        manifest["base_archive_sha256"] = "47bdb0753beb8a6b157cf2fec26fbe6b787f85ffea0dde579b0001d6cd663572"
        self.put("native/herdr-workspace.json", json.dumps(manifest))
        patch.write_bytes(fixture_line + fixture_line)
        duplicate = audit(self.root)
        self.assertFalse(duplicate["audit_passed"])
        self.assertEqual(duplicate["classified_paths"], [])
        self.assertEqual(
            {
                item["line"]
                for item in duplicate["findings"]
                if item["path"] == "native/herdr-workspace.patch"
                and item["code"] == "machine-local-path"
            },
            {1, 2},
        )
        for marker in (b"+", b"-"):
            patch.write_bytes(marker + fixture_line.lstrip())
            changed_line = audit(self.root)
            self.assertFalse(changed_line["audit_passed"])
            self.assertEqual(changed_line["classified_paths"], [])
            self.assertIn(
                {
                    "code": "machine-local-path",
                    "path": "native/herdr-workspace.patch",
                    "line": 1,
                },
                changed_line["findings"],
            )

    def test_symlink_and_fifo_sources_reject_without_following_or_blocking(self):
        outside = Path(self.directory.name + "-outside")
        self.addCleanup(lambda: outside.unlink(missing_ok=True))
        outside.write_text("ghp_" + "Z" * 36)
        (self.root / "rust/src/link.rs").symlink_to(outside)
        os.mkfifo(self.root / "rust/src/pipe.rs", 0o600)
        command = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve().parents[1] / "release_audit.py"),
                "--root",
                str(self.root),
            ],
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(command.returncode, 1)
        report = json.loads(command.stdout)
        codes = {(item["code"], item["path"]) for item in report["findings"]}
        self.assertIn(("unsafe-input", "rust/src/link.rs"), codes)
        self.assertIn(("unsafe-or-unreadable-input", "rust/src/pipe.rs"), codes)
        self.assertFalse(
            any(item["code"] == "credential-like-token" for item in report["findings"])
        )

    def test_declared_source_directory_symlinks_are_not_followed(self):
        (self.root / "rust/assets").rename(self.root / "original-assets")
        (self.root / "rust/assets").symlink_to(
            self.vendor / "src", target_is_directory=True
        )
        report = audit(self.root)
        self.assertIn(
            {"code": "unsafe-or-unreadable-input", "path": "rust/assets"},
            report["findings"],
        )
        self.assertFalse(
            any(item["path"].startswith("rust/assets/") for item in report["files"])
        )

    def test_vendor_changed_missing_and_unlisted_files_each_block(self):
        self.put("vendor/example/src/lib.rs", "// changed vendor bytes\n")
        (self.vendor / "tests/.gitkeep").unlink()
        self.put("vendor/example/unreviewed.txt", "unlisted\n")
        report = audit(self.root)
        codes = {(item["code"], item["path"]) for item in report["findings"]}
        self.assertIn(("vendor-checksum-mismatch", "vendor/example/src/lib.rs"), codes)
        self.assertIn(("missing-vendor-file", "vendor/example/tests/.gitkeep"), codes)
        self.assertIn(("unlisted-vendor-file", "vendor/example/unreviewed.txt"), codes)
        self.assertFalse(report["audit_passed"])

    def test_vendor_manifest_cannot_select_paths_outside_its_crate(self):
        self.witness["files"]["../../pyproject.toml"] = "0" * 64
        self.put("vendor/example/.cargo-checksum.json", json.dumps(self.witness))
        report = audit(self.root)
        self.assertIn(
            {
                "code": "invalid-vendor-checksum",
                "path": "vendor/example/.cargo-checksum.json",
            },
            report["findings"],
        )
        self.assertFalse(
            any(".." in entry["path"].split("/") for entry in report["files"])
        )

    def test_empty_or_absent_legal_and_onboarding_assets_are_visible_gaps(self):
        self.put("LICENSE", "")
        (self.root / "README.md").unlink()
        report = audit(self.root)
        codes = {item["code"] for item in report["findings"]}
        self.assertIn("missing-project-license", codes)
        self.assertIn("missing-project-readme", codes)
        self.assertFalse(report["audit_passed"])


if __name__ == "__main__":
    unittest.main()
