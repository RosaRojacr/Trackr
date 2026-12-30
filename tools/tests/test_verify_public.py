"""Failure boundaries of the public source checker; no builds or running services."""

import json
import os
from pathlib import Path
import tempfile
import unittest

from tools.verify_public import (
    canonical, check_cargo, check_companions, check_docs, check_layout, check_patches, unique_object,
)


class VerificationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def put(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def test_inventory_includes_ignored_files_but_not_git_internals(self):
        self.put(".git/index", "metadata")
        self.put(".gitignore", "*.db\n")
        self.put("src/main.rs", "fn main() {}")
        expected = {".gitignore", "src/main.rs"}
        check_layout(self.root, expected)
        extra = self.put("src/data.db", "not source")
        with self.assertRaisesRegex(ValueError, "unexpected"):
            check_layout(self.root, expected)
        extra.unlink()
        with self.assertRaisesRegex(ValueError, "missing"):
            check_layout(self.root, expected | {"absent"})

    def test_inventory_rejects_links_even_at_expected_paths(self):
        source = self.put("file", "source")
        alias = self.root / "alias"
        alias.symlink_to(source)
        with self.assertRaisesRegex(ValueError, "symlink"):
            check_layout(self.root, {"file", "alias"})
        alias.unlink()
        os.link(source, alias)
        with self.assertRaisesRegex(ValueError, "unsafe"):
            check_layout(self.root, {"file", "alias"})

    def test_local_links_images_references_and_headings(self):
        self.put("README.md", "# Project!\n## Build from source\n## Build from source\n")
        self.put("assets/example image.png", "image")
        name = "docs/guide.md"
        good = ("[top](../README.md#project) and [build](../README.md#build-from-source-1)\n"
                "![image](../assets/example%20image.png)\n[ref]: ../README.md\n"
                "See `../README.md` or [upstream](https://example.org/README.md).\n")
        doc = self.put(name, good)
        files = {name, "README.md", "assets/example image.png"}
        check_docs(self.root, files)
        for bad in ("[missing](gone)", "![image](missing.png)", "`absent.md`", "`verification/report.json`",
                    "[ref]: ../../outside", "[missing](../README.md#typo)", '<a href="absent.md">',
                    "[escape](file:///etc/passwd)"):
            with self.subTest(bad=bad):
                doc.write_text(good + bad)
                with self.assertRaisesRegex(ValueError, "missing"):
                    check_docs(self.root, files)

    def test_both_manifests_and_lockfiles_must_match_the_public_configuration(self):
        self.put("vendor/example/Cargo.toml", '[package]\nname="example"\nversion="1"\n')
        self.put("vendor/example/.cargo-checksum.json", json.dumps({"package": "a" * 64}))
        manifest = '[features]\ndefault=[]\n'
        dependency = '[dependencies.herdr-trackr]\ndefault-features=false\n'
        lock = '[[package]]\nname="example"\nversion="1"\nsource="registry"\nchecksum="' + "a" * 64 + '"\n'
        for crate in ("rust", "agent_tools"):
            self.put(crate + "/Cargo.toml", manifest + (dependency if crate == "agent_tools" else ""))
            self.put(crate + "/Cargo.lock", lock)
        check_cargo(self.root)
        for crate in ("rust", "agent_tools"):
            self.put(crate + "/Cargo.lock", lock.replace("a" * 64, "b" * 64))
            with self.assertRaisesRegex(ValueError, "mismatched"):
                check_cargo(self.root)
            self.put(crate + "/Cargo.lock", lock)
            path = self.root / crate / "Cargo.toml"
            original = path.read_text()
            path.write_text(original.replace("[]", '["extra"]'))
            with self.assertRaisesRegex(ValueError, "default features"):
                check_cargo(self.root)
            path.write_text(original)
        self.put("agent_tools/Cargo.toml", manifest + dependency.replace("false", "true"))
        with self.assertRaisesRegex(ValueError, "backend default"):
            check_cargo(self.root)

    def test_companion_cannot_self_certify_a_replacement_patch(self):
        path = "native/herdr-workspace.json"
        self.put(path, json.dumps({"patch": "native/other.patch", "patch_sha256": "0" * 64}))
        with self.assertRaisesRegex(ValueError, "manifest changed"):
            check_companions(self.root, {"native/other.patch": "0" * 64})

    def test_current_historical_and_overlay_patches_are_all_required(self):
        base, overlay, current, historical = (f"native/{name}.patch" for name in ("base", "guards", "new", "old"))
        manifests = {
            "native/herdr-workspace.json": {
                "patch": base, "patch_sha256": "a" * 64,
                "guard_overlay": {"apply_after": base, "path": overlay, "sha256": "b" * 64},
            },
            "native/omp-integrated.json": {
                "patch_order": [{"path": current, "sha256": "c" * 64}],
                "historical_18_2_6": {"patch_order": [
                    {"path": historical, "sha256": "d" * 64, "manifest": "native/old.json"},
                ]},
            },
            "native/old.json": {"patch_sha256": "d" * 64},
        }
        hashes = dict.fromkeys(manifests, "0" * 64)
        hashes.update({base: "a" * 64, overlay: "b" * 64, current: "c" * 64, historical: "d" * 64})
        check_patches(manifests, hashes)
        for patch in (base, overlay, current, historical):
            with self.subTest(patch=patch), self.assertRaisesRegex(ValueError, "checksum"):
                check_patches(manifests, hashes | {patch: "f" * 64})
        with self.assertRaisesRegex(ValueError, "unexpected"):
            check_patches(manifests, hashes | {"native/extra.patch": "e" * 64})
        manifests["native/herdr-workspace.json"]["guard_overlay"]["apply_after"] = current
        with self.assertRaisesRegex(ValueError, "order"):
            check_patches(manifests, hashes)

    def test_json_comparison_ignores_format_not_order_types_or_duplicate_keys(self):
        self.assertEqual(canonical({"a": 1, "b": True}), canonical(json.loads('{"b":true, "a":1}')))
        self.assertNotEqual(canonical({"a": True}), canonical({"a": 1}))
        self.assertNotEqual(canonical([1, 2]), canonical([2, 1]))
        with self.assertRaisesRegex(ValueError, "duplicate"):
            json.loads('{"a":1,"a":2}', object_pairs_hook=unique_object)


if __name__ == "__main__":
    unittest.main()
