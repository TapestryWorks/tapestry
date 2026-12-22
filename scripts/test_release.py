import copy
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import release


def metadata():
    packages = [{"name": n, "version": "0.1.0", "publish": ["crates-io"],
                 "repository": release.REPOSITORY, "dependencies": []}
                for n in release.PACKAGES]
    for p in packages[1:]:
        p["dependencies"].append({"name": "tapestry-protocol", "req": "=0.1.0",
                                  "path": "/example", "kind": None})
    return {"packages": packages}


def archive(source=b"hello", lock=b"lock", release_metadata=False):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        files = [("Cargo.lock", lock), ("src/lib.rs", source)]
        if release_metadata:
            files += [("LICENSE", Path("LICENSE").read_bytes()),
                      (".cargo_vcs_info.json", json.dumps({"git": {"sha1": "abc"},
                                         "path_in_vcs": "crates/tapestry-protocol"}).encode())]
        for name, data in files:
            member = tarfile.TarInfo("tapestry-protocol-0.1.0/" + name)
            member.size = len(data)
            tar.addfile(member, io.BytesIO(data))
    return buf.getvalue()


class ReleaseTests(unittest.TestCase):
    def test_plan(self):
        version, order = release.validate(metadata(), "v0.1.0")
        self.assertEqual(version, "0.1.0")
        self.assertEqual(set(order), set(release.PACKAGES))
        self.assertEqual(order[0], "tapestry-protocol")

    def test_version_and_allowlist_fail_closed(self):
        with self.assertRaises(ValueError):
            release.validate(metadata(), "v0.1.1")
        m = metadata()
        m["packages"].append(copy.deepcopy(m["packages"][0]))
        m["packages"][-1]["name"] = "unexpected-binary"
        with self.assertRaises(ValueError):
            release.validate(m, "v0.1.0")

    def test_requires_versioned_internal_paths(self):
        m = metadata()
        m["packages"][3]["dependencies"][0]["req"] = "*"
        with self.assertRaises(ValueError):
            release.validate(m, "v0.1.0")

    def test_unexpected_binary_target_fails(self):
        m = metadata()
        m["packages"][0]["targets"] = [{"name": "unrelated", "kind": ["bin"]}]
        with self.assertRaisesRegex(ValueError, "unexpected binary"):
            release.validate(m, "v0.1.0")

    def test_cycles_fail(self):
        m = metadata()
        m["packages"][0]["dependencies"].append(
            {"name": "tapestry-core", "req": "=0.1.0", "path": "/example", "kind": None})
        with self.assertRaises(ValueError):
            release.validate(m, "v0.1.0")

    def test_existing_source_matches_not_lock(self):
        local = archive()
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "local.crate"
            path.write_bytes(local)
            row = {"vers": "0.1.0", "yanked": False}
            with patch.object(release, "remote_archive", return_value=archive(lock=b"changed")):
                release.verify_existing("tapestry-protocol", row, path)
            with patch.object(release, "remote_archive", return_value=archive(source=b"changed")):
                with self.assertRaises(ValueError):
                    release.verify_existing("tapestry-protocol", row, path)
            with self.assertRaises(ValueError):
                release.verify_existing("tapestry-protocol", dict(row, yanked=True), path)

    def test_registry_preflight_and_underscore_conflict(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            (path / "tapestry-protocol-0.1.0.crate").write_bytes(archive(release_metadata=True))
            names = ["tapestry-protocol"]
            with patch.object(release.subprocess, "check_output", return_value="abc"), \
                    patch.object(release, "entries", return_value=[]):
                self.assertEqual(release.inspect_registry("0.1.0", names, path), names)
            with patch.object(release.subprocess, "check_output", return_value="abc"), \
                    patch.object(release, "entries", side_effect=[[], [{"vers": "0.1.0"}]]):
                with self.assertRaisesRegex(ValueError, "underscore"):
                    release.inspect_registry("0.1.0", names, path)

    def test_missing_token_or_unprotected_tag_denied(self):
        env = {"GITHUB_ACTIONS": "true", "GITHUB_REF": "refs/tags/v0.1.0",
               "GITHUB_REF_PROTECTED": "true", "GITHUB_REPOSITORY": "TapestryWorks/tapestry"}
        with self.assertRaisesRegex(ValueError, "Missing CARGO_REGISTRY_TOKEN"):
            release.validate_publish_context(env, "v0.1.0")
        env["GITHUB_REF_PROTECTED"] = "false"
        with self.assertRaisesRegex(ValueError, "protected release tag"):
            release.validate_publish_context(env, "v0.1.0")

    def test_publish_only_remaining_after_preflight(self):
        row = {"vers": "0.1.0", "yanked": False}
        with patch.object(release, "inspect_registry", return_value=["tapestry-core"]), \
                patch.object(release, "entries", side_effect=[[], [row]]), \
                patch.object(release.subprocess, "run") as command, \
                patch.object(release, "verify_existing") as verify:
            release.publish("0.1.0", ["tapestry-protocol", "tapestry-core"], Path("/tmp"))
            command.assert_called_once_with(["cargo", "publish", "--registry", "crates-io",
                                             "-p", "tapestry-core", "--all-features", "--no-verify"],
                                            check=True)
            verify.assert_called_once()

    def test_conflicting_registry_name(self):
        with patch.object(release, "get", return_value=b'{"crate":{"repository":"https://example.com"}}'):
            with self.assertRaises(ValueError):
                release.verify_name("tapestry-protocol", [{"vers": "0.1.0"}])


if __name__ == "__main__":
    unittest.main()
