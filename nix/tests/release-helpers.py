import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


BUILD_SCRIPT, STAGE_SCRIPT, BASE_SCRIPT, COMPOSE, CONFIG = sys.argv[1:6]
sys.argv[1:] = []

FAKE_TOOL = r'''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

tool = Path(sys.argv[0]).name
args = sys.argv[1:]
with open(os.environ["TEST_CALLS"], "a") as log:
    log.write(json.dumps([tool, *args]) + "\n")
operation = tool + ":" + (args[1] if tool == "gh" else args[0])
if os.environ.get("TEST_FAIL") in (tool, operation):
    print("simulated " + operation + " failure", file=sys.stderr)
    sys.exit(41)

root = Path(os.environ["TEST_ROOT"])
if tool == "auxide":
    assert args == ["--version"]
    print("auxide", os.environ.get("TEST_VERSION", os.environ["AUXIDE_RELEASE_VERSION"]))
elif tool == "nix":
    if args == ["build", "--impure", "--no-link", "--print-out-paths", ".#auxide"]:
        print(root / "package")
    elif args == ["build", "--impure", "--no-link", "--print-out-paths", ".#oci-image"]:
        print(root / "image.tar.gz")
    elif args[:2] == ["path-info", "--derivation"]:
        print(args[2] + ".drv")
    elif args == ["flake", "metadata", "--json"]:
        print(json.dumps({"locked": {"rev": os.environ["GITHUB_SHA"]}}))
    elif args == ["flake", "archive", "--json", "--no-update-lock-file"]:
        (root / "archived").touch()
    elif args[:2] == ["path-info", "--json"]:
        print(json.dumps({str(root / "package"): {"closureSize": 123}}))
    else:
        sys.exit("unexpected nix command: " + repr(args))
elif tool == "sbomnix":
    assert args[:2] == ["--impure", ".#auxide"]
    assert (root / "archived").exists(), "flake sources unavailable for package metadata"
    assert os.environ["AUXIDE_RELEASE_VERSION"] == "0.1.0"
    for flag, data in [
        ("--cdx", {"bomFormat": "CycloneDX", "specVersion": "1.6"}),
        ("--spdx", {"spdxVersion": "SPDX-2.3"}),
    ]:
        Path(args[args.index(flag) + 1]).write_text(json.dumps(data))
    Path(args[args.index("--csv") + 1]).write_text("name,version\nauxide,0.1.0\n")
elif tool == "provenance":
    Path(args[args.index("--out") + 1]).write_text(json.dumps({"subject": args[0]}))
elif tool == "gh":
    assert args[0] == "release"
    if args[1:] == ["view", "--json", "tagName", "--jq", ".tagName"]:
        print(os.environ["TEST_PREVIOUS"])
        sys.exit(0)
    assert args[2] == "v0.1.0"
    if args[1] == "view":
        state = os.environ.get("TEST_RELEASE", "missing")
        if state == "missing":
            sys.exit(1)
        print(json.dumps({
            "isDraft": state == "draft",
            "targetCommitish": os.environ.get("TEST_TARGET", os.environ["GITHUB_SHA"]),
        }))
    elif args[1] not in ["create", "upload"]:
        sys.exit("unexpected gh command: " + repr(args))
else:
    sys.exit("unexpected tool: " + tool)
'''


class ReleaseHelpers(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="auxide release tests ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.repo = self.root / "repository"
        self.repo.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for tool in ["nix", "gh", "sbomnix", "provenance"]:
            path = self.bin / tool
            path.write_text(FAKE_TOOL.replace("#!/usr/bin/env python3", "#!" + sys.executable, 1))
            path.chmod(0o755)
        self.calls_file = self.root / "calls.jsonl"
        self.env = {
            **os.environ,
            "PATH": str(self.bin) + os.pathsep + os.environ["PATH"],
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Release fixture",
            "GIT_COMMITTER_NAME": "Release fixture",
            "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
            "TEST_ROOT": str(self.root),
            "TEST_CALLS": str(self.calls_file),
            "TEST_FAIL": "",
            "TEST_RELEASE": "missing",
            "TEST_PREVIOUS": "auxide-2026.12.10-gd171774fbf1e",
            "PREVIOUS_TAG": "auxide-2026.12.10-gd171774fbf1e",
        }
        self.run_command(["git", "init", "-q"])
        for name in ["Cargo.lock", "flake.lock"]:
            (self.repo / name).write_text(name + " fixture\n")
        shutil.copyfile(COMPOSE, self.repo / "compose.yaml")
        shutil.copyfile(CONFIG, self.repo / "config.example.toml")
        self.run_command(["git", "add", "."])
        self.run_command(["git", "commit", "-qm", "Fixture"])
        self.env["GITHUB_SHA"] = self.run_command(["git", "rev-parse", "HEAD"]).stdout.strip()
        binary = self.root / "package" / "bin" / "auxide"
        binary.parent.mkdir(parents=True)
        binary.symlink_to(self.bin / "nix")
        (self.root / "image.tar.gz").write_bytes(b"fixture OCI archive\n")
        self.bundle = self.repo / ".release" / "bundle with spaces"

    def run_command(self, args, success=True):
        result = subprocess.run(
            args, cwd=self.repo, env=self.env, text=True, capture_output=True, timeout=30
        )
        if success:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def build(self, success=True):
        return self.run_command(
            ["bash", BUILD_SCRIPT, "v0.1.0", str(self.bundle)], success
        )

    def stage(self, success=True):
        return self.run_command(
            ["bash", STAGE_SCRIPT, "v0.1.0", str(self.bundle)], success
        )

    def calls(self, tool=None):
        if not self.calls_file.exists():
            return []
        calls = [json.loads(line) for line in self.calls_file.read_text().splitlines()]
        return [call for call in calls if tool is None or call[0] == tool]

    def test_no_release_for_an_unchanged_or_older_commit(self):
        self.env["TEST_PREVIOUS"] = "v0.1.0"
        self.run_command(["git", "commit", "-qm", "Published", "--allow-empty"])
        self.run_command(["git", "tag", "v0.1.0"])
        self.assertEqual(self.run_command(["bash", BASE_SCRIPT]).stdout, "")
        self.run_command(["git", "checkout", "-q", "HEAD^"])
        self.assertEqual(self.run_command(["bash", BASE_SCRIPT]).stdout, "")

    def test_first_semver_release_compares_with_last_dated_tag(self):
        previous = "auxide-2026.12.10-gd171774fbf1e"
        self.env["TEST_PREVIOUS"] = previous
        self.run_command(["git", "tag", previous])
        self.run_command(["git", "commit", "-qm", "Switch releases", "--allow-empty"])
        self.assertEqual(
            self.run_command(["bash", BASE_SCRIPT]).stdout.splitlines(),
            ["version=0.1.0", f"previous={previous}"],
        )

    def test_five_changes_use_one_base_and_defer_version_to_drafter(self):
        self.env["TEST_PREVIOUS"] = "v0.1.0"
        self.run_command(["git", "tag", "v0.1.0"])
        for index in range(5):
            self.run_command(["git", "commit", "-qm", f"Dependency {index}", "--allow-empty"])
        self.assertEqual(self.run_command(["bash", BASE_SCRIPT]).stdout, "previous=v0.1.0\n")

    def test_missing_tag_or_failed_lookup_cannot_start_a_release(self):
        self.env["TEST_PREVIOUS"] = "v0.1.0"
        self.run_command(["bash", BASE_SCRIPT], success=False)
        self.env["TEST_FAIL"] = "gh:view"
        self.run_command(["bash", BASE_SCRIPT], success=False)

    def test_invalid_tag_or_mismatched_binary_cannot_build_a_bundle(self):
        self.run_command(["bash", BUILD_SCRIPT, "v0.01.0"], success=False)
        self.assertEqual(self.calls(), [])
        self.env["TEST_VERSION"] = "0.0.0-dev"
        self.assertIn("does not match", self.build(success=False).stderr)
        self.assertFalse((self.bundle / "SHA256SUMS").exists())

    def test_bundle_preserves_identity_and_hashes_every_artifact(self):
        self.env["RELEASE_CHANGES"] = "## Features\n\n- A title with $(exit 1) and `code`"
        self.build()
        self.assertIn(
            self.env["RELEASE_CHANGES"], (self.bundle / "RELEASE_NOTES.md").read_text()
        )
        manifest = json.loads((self.bundle / "manifest.json").read_text())
        self.assertEqual(manifest["source"]["commit"], self.env["GITHUB_SHA"])
        self.assertEqual(manifest["release"], "v0.1.0")
        self.assertEqual(manifest["outputs"]["package"]["storePath"], str(self.root / "package"))
        self.assertEqual(
            manifest["outputs"]["ociImage"]["derivation"], str(self.root / "image.tar.gz.drv")
        )
        for name in ["Cargo.lock", "flake.lock", "config.example.toml"]:
            self.assertEqual(
                (self.bundle / name).read_bytes(), (self.repo / name).read_bytes()
            )
        compose = (self.bundle / "compose.yaml").read_text()
        self.assertIn("ghcr.io/joshcazalas/auxide:v0.1.0}", compose)
        self.assertNotIn("0.0.0-dev", compose)
        self.assertIn(
            "/blob/v0.1.0/docs/docker-compose.md", (self.bundle / "RELEASE_NOTES.md").read_text()
        )
        self.assertEqual(
            (self.bundle / "auxide-oci.tar.gz").read_bytes(),
            (self.root / "image.tar.gz").read_bytes(),
        )
        for name in [
            "auxide.cdx.json",
            "auxide.spdx.json",
            "auxide-provenance.json",
            "auxide-closure.json",
            "flake-metadata.json",
        ]:
            self.assertTrue(json.loads((self.bundle / name).read_text()))
        sums = {}
        for line in (self.bundle / "SHA256SUMS").read_text().splitlines():
            digest, name = line.split("  ", 1)
            sums[name] = digest
            self.assertEqual(
                digest, hashlib.sha256((self.bundle / name).read_bytes()).hexdigest()
            )
        self.assertEqual(set(sums), {p.name for p in self.bundle.iterdir()} - {"SHA256SUMS"})
        self.assertEqual(self.calls("gh"), [])

    def test_dirty_source_is_refused_before_building(self):
        (self.repo / "Cargo.lock").write_text("changed\n")
        result = self.build(success=False)
        self.assertIn("dirty tracked worktree", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_artifact_tool_failures_stop_bundle_creation(self):
        for tool in ["nix", "sbomnix", "provenance"]:
            with self.subTest(tool=tool):
                shutil.rmtree(self.bundle, ignore_errors=True)
                self.env["TEST_FAIL"] = tool
                result = self.build(success=False)
                self.assertIn("simulated", result.stderr)
                self.assertFalse((self.bundle / "SHA256SUMS").exists())

    def test_missing_bundle_never_calls_github(self):
        self.stage(success=False)
        self.assertEqual(self.calls("gh"), [])

    def test_missing_or_empty_checksums_never_call_github(self):
        self.bundle.mkdir(parents=True)
        self.stage(success=False)
        (self.bundle / "SHA256SUMS").write_text("")
        self.stage(success=False)
        self.assertEqual(self.calls("gh"), [])

    def test_changed_and_missing_artifacts_block_publication(self):
        self.build()
        image = self.bundle / "auxide-oci.tar.gz"
        image.write_bytes(b"changed")
        self.stage(success=False)
        image.unlink()
        self.stage(success=False)
        self.assertEqual(self.calls("gh"), [])

    def test_valid_bundle_for_another_tag_or_commit_never_calls_github(self):
        self.build()
        self.run_command(["bash", STAGE_SCRIPT, "v0.2.0", str(self.bundle)], success=False)
        self.env["GITHUB_SHA"] = "a" * 40
        self.stage(success=False)
        self.assertEqual(self.calls("gh"), [])

    def test_unhashed_upload_never_calls_github(self):
        self.build()
        (self.bundle / "extra asset").write_text("not in the checksums")
        self.stage(success=False)
        self.assertEqual(self.calls("gh"), [])

    def test_new_release_is_created_as_draft_with_exact_commit_and_assets(self):
        self.build()
        self.stage()
        calls = self.calls("gh")
        self.assertEqual([call[2] for call in calls], ["view", "view", "create"])
        create = calls[2]
        self.assertIn("--draft", create)
        self.assertEqual(create[create.index("--target") + 1], self.env["GITHUB_SHA"])
        self.assertEqual(
            create[create.index("--notes-file") + 1], str(self.bundle / "RELEASE_NOTES.md")
        )
        self.assertEqual(
            {str(p) for p in self.bundle.iterdir()}, set(create[4:create.index("--draft")])
        )

    def test_draft_retry_replaces_assets_before_publishing(self):
        self.build()
        self.env["TEST_RELEASE"] = "draft"
        self.stage()
        calls = self.calls("gh")
        self.assertEqual([call[2] for call in calls], ["view", "view", "upload"])
        self.assertIn("--clobber", calls[2])

    def test_published_release_is_not_modified(self):
        self.build()
        self.env["TEST_RELEASE"] = "published"
        self.stage(success=False)
        self.assertEqual([call[2] for call in self.calls("gh")], ["view", "view"])

    def test_draft_for_different_commit_cannot_be_reused(self):
        self.build()
        self.env.update(TEST_RELEASE="draft", TEST_TARGET="a" * 40)
        self.stage(success=False)
        self.assertEqual([call[2] for call in self.calls("gh")], ["view", "view"])

    def test_existing_tag_blocks_staging_before_registry_upload(self):
        self.build()
        self.run_command(["git", "tag", "v0.1.0"])
        self.stage(success=False)
        self.assertEqual([call[2] for call in self.calls("gh")], ["view"])

    def test_newer_publication_invalidates_an_old_plan(self):
        self.build()
        self.env["TEST_PREVIOUS"] = "v0.2.0"
        self.stage(success=False)
        self.assertEqual([call[2] for call in self.calls("gh")], ["view"])

    def test_failed_upload_cannot_publish_a_draft(self):
        self.build()
        self.env.update(TEST_RELEASE="draft", TEST_FAIL="gh:upload")
        self.stage(success=False)
        self.assertNotIn("edit", [call[2] for call in self.calls("gh")])

    def test_failed_create_cannot_publish_a_release(self):
        self.build()
        self.env["TEST_FAIL"] = "gh:create"
        self.stage(success=False)
        self.assertNotIn("edit", [call[2] for call in self.calls("gh")])

    def test_authentication_failure_is_reported(self):
        self.build()
        self.env["TEST_FAIL"] = "gh"
        self.assertIn("simulated", self.stage(success=False).stderr)


unittest.main(verbosity=2)
