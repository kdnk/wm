#!/usr/bin/env python3
# Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
VERSION = "1.2.3"
TAG = "v" + VERSION
ARCHIVE = f"wm-universal-macos-{VERSION}.tar.gz"
BASE = "a" * 40
CANDIDATE = "b" * 40
NEWER = "c" * 40


def fixture_command(command, args):
    state_path = Path(os.environ["RELEASE_TEST_STATE"])
    state = json.loads(state_path.read_text())
    assets = state_path.parent / "archive"
    if command == "gh":
        if args[:2] == ["api", "repos/kdnk/wm/commits/main"]:
            print(state["main"])
        elif args[:2] == ["api", f"repos/kdnk/wm/compare/{CANDIDATE}...main"]:
            print({BASE: "behind", CANDIDATE: "identical", NEWER: "ahead"}[state["main"]])
        elif args[:2] == ["release", "download"]:
            destination = Path(args[args.index("--dir") + 1])
            destination.mkdir(parents=True, exist_ok=True)
            (destination / ARCHIVE).write_bytes(assets.read_bytes())
        else:
            if args[:2] == ["release", "upload"]:
                shutil.copyfile(args[3], assets)
            fake_gh = state_path.parent / "fake-gh"
            os.execv(fake_gh, [str(fake_gh), *args])
    elif command == "but":
        if args[:2] == ["config", "target"]:
            print(json.dumps(dict(branch="origin/main", remote_url="https://github.com/kdnk/wm",
                                  sha=state["main"])))
        elif args[0] == "commit":
            assert args[-2:] == ["Cargo.toml", "Cargo.lock"]
            state["branch"] = args[args.index("-b") + 1]
            state["head"] = CANDIDATE
        elif args[0] == "merge":
            assert args[1] == state["branch"]
            assert "--ff-only" in args
            if state.pop("fail_before_push", False):
                state_path.write_text(json.dumps(state))
                print("Push interrupted", file=sys.stderr)
                return 1
            state.update(main=CANDIDATE, branch="main")
        elif args[0] not in ["status", "diff"]:
            raise AssertionError(args)
    elif command == "git":
        if args[:2] == ["remote", "get-url"]:
            print("https://github.com/kdnk/wm.git")
        elif args[0] == "config":
            print({"branch.main.remote": "origin", "branch.main.merge": "refs/heads/main"}[args[-1]])
        elif args[0] == "show-ref":
            return int(args[-1] != "refs/heads/" + state["branch"])
        elif args[0] == "rev-parse":
            ref = args[-1].removesuffix("^{commit}").removeprefix("refs/heads/")
            if ref == "--show-toplevel":
                print(Path.cwd())
            elif ref == "main" or ref == "origin/main":
                print(state["main"])
            elif ref in ("HEAD", state["branch"], state["head"]):
                print(state["head"])
            else:
                return 1
        elif args[0] == "show":
            revision, file = args[-1].split(":", 1)
            assert revision in [state["head"], state["main"], BASE, CANDIDATE]
            print(Path(file).read_text(), end="")
        elif args[:2] == ["merge-base", "--is-ancestor"]:
            commits = [BASE, CANDIDATE, NEWER]
            ancestry = [state["main"] if ref == "refs/heads/main" else ref for ref in args[2:]]
            return int(commits.index(ancestry[0]) > commits.index(ancestry[1]))
        elif args[0] not in ["status", "diff", "ls-files"]:
            raise AssertionError(args)
    state["calls"].append([command, *args])
    state_path.write_text(json.dumps(state))
    return 0


class ReleaseCommandTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="wm-bun-release-")
        self.addCleanup(scratch.cleanup)
        self.temp = Path(scratch.name)
        self.repo = self.temp / "checkout"
        self.scripts = self.repo / "scripts"
        self.scripts.mkdir(parents=True)
        self.bin = self.temp / "bin"
        self.bin.mkdir()
        self.state = self.temp / "state.json"
        self.state.write_text(json.dumps({
            "main": BASE, "head": BASE, "branch": "main", "calls": [],
            "tags": {}, "tag_objects": {}, "releases": [],
        }))
        tmp_alias = self.temp / "tmp-link"
        tmp_alias.symlink_to(self.temp.resolve(), target_is_directory=True)
        self.env = dict(os.environ, HOME=str(self.temp), TMPDIR=str(tmp_alias),
                        XDG_CACHE_HOME=str(self.temp / "cache"), RELEASE_TEST_STATE=str(self.state),
                        PATH=str(self.bin) + os.pathsep + os.defpath)
        self.bun = shutil.which("bun")
        self.assertIsNotNone(self.bun, "Install Bun to run the release command fixture.")
        shutil.copy(ROOT / "scripts/release.ts", self.scripts)
        shutil.copy(ROOT / "scripts/release.py", self.scripts)
        self.manifest = '[package]\nname = "wm"\nversion = "1.2.2"\n'
        self.lockfile = ('version = 4\n\n[[package]]\nname = "dep"\nversion = "1.2.2"\n\n'
                         '[[package]]\nname = "wm"\nversion = "1.2.2"\n')
        (self.repo / "Cargo.toml").write_text(self.manifest)
        (self.repo / "Cargo.lock").write_text(self.lockfile)
        for command in ["gh", "but", "git"]:
            self.executable(self.bin / command,
                            f"import runpy,sys\nfixture = runpy.run_path({str(Path(__file__).resolve())!r})\n"
                            f"sys.exit(fixture['fixture_command']({command!r}, sys.argv[1:]))\n")
        fake_gh = self.temp / "fake-gh"
        fake_gh.write_text(runpy.run_path(str(ROOT / "tests/release-workflow-test.py"))["FAKE_GH"])
        fake_gh.chmod(0o700)
        (self.scripts / "verify-local.sh").write_text('echo checked >> "$HOME/verifications"\n')
        (self.scripts / "package-release.sh").write_text(
            f'set -eu\ntest "$1" = "{CANDIDATE}" || test "$1" = "{NEWER}"\nmkdir -p "$2"\n'
            f'printf "verified fixture" > "$2/{ARCHIVE}"\necho packaged >> "$HOME/builds"\n')
        (self.scripts / "install-release.py").write_text(
            'import os,sys\nfrom pathlib import Path\n'
            'prefix = Path(sys.argv[sys.argv.index("--prefix") + 1])\n'
            'assert prefix == prefix.resolve(), f"Installation prefix contains a symlink: {prefix}"\n'
            'assert Path(sys.argv[1]).read_bytes() == b"verified fixture"\n'
            'wm = prefix / "bin/wm"\nwm.parent.mkdir(parents=True)\n'
            f'wm.write_text("#!/bin/sh\\necho wm {VERSION}\\n")\nwm.chmod(0o700)\n'
            'with (Path(os.environ["HOME"]) / "installed").open("a") as log: print(prefix, file=log)\n')

    def executable(self, path, body):
        path.write_text(f"#!{sys.executable}\n" + body)
        path.chmod(0o700)

    def invoke(self, *args, success=True):
        result = subprocess.run([self.bun, "scripts/release.ts", *args], cwd=self.repo,
                                env=self.env, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        return result

    def test_invalid_arguments_leave_the_checkout_untouched(self):
        for args in [[], ["01.2.3"], ["1.2.3; touch injected"], ["1.2.3", "extra"]]:
            with self.subTest(args=args):
                self.invoke(*args, success=False)
        self.assertEqual((self.repo / "Cargo.toml").read_text(), self.manifest)
        self.assertEqual((self.repo / "Cargo.lock").read_text(), self.lockfile)
        self.assertFalse((self.repo / "injected").exists())

    def test_publish_and_retry_the_same_version(self):
        self.invoke(VERSION)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], CANDIDATE)
        self.assertEqual(state["tags"][TAG], {"type": "commit", "sha": CANDIDATE})
        self.assertFalse(state["releases"][0]["draft"])
        self.assertEqual((self.repo / "Cargo.toml").read_text(), self.manifest.replace("1.2.2", VERSION))
        self.assertEqual((self.repo / "Cargo.lock").read_text(),
                         self.lockfile.replace('name = "wm"\nversion = "1.2.2"',
                                               'name = "wm"\nversion = "1.2.3"'))
        self.invoke(VERSION)
        self.assertEqual((self.temp / "builds").read_text().splitlines(), ["packaged"])
        self.assertEqual(len((self.temp / "installed").read_text().splitlines()), 2)
        self.assertEqual((self.temp / "verifications").read_text().splitlines(), ["checked"])
        calls = json.loads(self.state.read_text())["calls"]
        self.assertEqual(sum(args[:2] == ["release", "upload"] for args in calls), 1)

        (self.temp / "archive").write_bytes(b"damaged public archive")
        self.invoke(VERSION, success=False)
        self.assertEqual(len((self.temp / "installed").read_text().splitlines()), 2)

    def test_failed_verification_stops_before_packaging_or_pushing(self):
        (self.scripts / "verify-local.sh").write_text("exit 42\n")
        self.invoke(VERSION, success=False)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], BASE)
        self.assertEqual(state["tags"], {})
        self.assertEqual(state["releases"], [])
        self.assertFalse((self.temp / "builds").exists())

    def test_interrupted_tag_creation_keeps_verified_commit_after_main_advances(self):
        state = json.loads(self.state.read_text())
        state["fail_before_tag"] = True
        self.state.write_text(json.dumps(state))
        result = self.invoke(VERSION, success=False)
        self.assertIn("Tag creation interrupted", result.stderr)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], CANDIDATE)
        self.assertEqual(state["tags"], {})

        state.update(main=NEWER, head=NEWER)
        self.state.write_text(json.dumps(state))
        self.invoke(VERSION)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], NEWER)
        self.assertEqual(state["tags"][TAG]["sha"], CANDIDATE)
        self.assertFalse(state["releases"][0]["draft"])
        self.assertEqual((self.temp / "builds").read_text().splitlines(), ["packaged"])

    def test_interrupted_push_can_retry_the_verified_commit(self):
        state = json.loads(self.state.read_text())
        state["fail_before_push"] = True
        self.state.write_text(json.dumps(state))
        result = self.invoke(VERSION, success=False)
        self.assertIn("Push interrupted", result.stderr)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], BASE)
        self.assertEqual(state["tags"], {})

        cached = self.temp / "cache/wm/releases" / CANDIDATE
        retained = self.temp / "retained"
        cached.rename(retained)
        self.invoke(VERSION, success=False)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], BASE)
        self.assertEqual(state["tags"], {})
        retained.rename(cached)

        self.invoke(VERSION)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], CANDIDATE)
        self.assertEqual(state["tags"][TAG]["sha"], CANDIDATE)
        self.assertFalse(state["releases"][0]["draft"])
        self.assertEqual((self.temp / "builds").read_text().splitlines(), ["packaged"])

    def test_interrupted_draft_requires_its_verified_archive_after_main_advances(self):
        state = json.loads(self.state.read_text())
        state["fail_upload"] = True
        self.state.write_text(json.dumps(state))
        self.invoke(VERSION, success=False)
        state = json.loads(self.state.read_text())
        self.assertTrue(state["releases"][0]["draft"])
        state.update(main=NEWER, head=NEWER)
        self.state.write_text(json.dumps(state))
        cached = self.temp / "cache/wm/releases" / CANDIDATE
        retained = self.temp / "retained"
        cached.rename(retained)
        self.invoke(VERSION, success=False)
        calls = json.loads(self.state.read_text())["calls"]
        self.assertEqual(sum(args[:2] == ["release", "upload"] for args in calls), 1)
        self.assertEqual((self.temp / "builds").read_text().splitlines(), ["packaged"])
        retained.rename(cached)
        self.invoke(VERSION)
        state = json.loads(self.state.read_text())
        self.assertEqual(state["main"], NEWER)
        self.assertEqual(state["tags"][TAG]["sha"], CANDIDATE)
        self.assertFalse(state["releases"][0]["draft"])
        self.assertEqual((self.temp / "builds").read_text().splitlines(), ["packaged"])
        self.assertEqual((self.temp / "verifications").read_text().splitlines(), ["checked"])


if __name__ == "__main__":
    unittest.main()
