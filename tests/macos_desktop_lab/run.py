#!/usr/bin/env python3
"""macOS desktop credential-fill lab.

Builds agentenv (with test-support, for the delayed command provider) and the
AppKit fixture, signs a lab copy of agentenv with the local agentenv signing
identity so the Accessibility grant survives rebuilds, launches the fixture in
the background, and runs success and refusal cases through
`agentenv credential fill --backend desktop`.

Only the fixture reads back its own synthetic text, and it reports lengths and
match results; the lab additionally checks that the synthetic value never
appears in agentenv's stdout or stderr.

The first run lists the lab executable under System Settings > Privacy &
Security > Accessibility; enable it there and run the lab again.

Usage: python3 tests/macos_desktop_lab/run.py [--skip-build] [--identity SHA1]
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

LAB = Path(__file__).resolve().parent
REPO = LAB.parent.parent
OUT = REPO / "target" / "macos_desktop_lab"
BUNDLE_ID = "dev.agentenv.desktop-fixture"
WINDOW = "agentenv desktop fixture"
IDENTIFIER = "io.github.ii999.agentenv"
SYNTHETIC = '  Synthetic 密码🔑 "quoted" \\  '
JUNK = "previous content"


def fail(message: str) -> None:
    print(f"macos_desktop_lab: FAIL: {message}", file=sys.stderr)
    sys.exit(1)


def signing_identity() -> str:
    listing = subprocess.run(
        ["security", "find-identity", "-p", "codesigning"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    for line in listing.splitlines():
        if '"agentenv local code signing"' in line:
            return line.split()[1]
    fail("no 'agentenv local code signing' identity; run 'agentenv keychain setup' first")
    raise AssertionError


def build(skip: bool, identity: str) -> tuple[Path, Path, Path]:
    if not skip:
        subprocess.run(
            ["cargo", "build", "--features", "test-support", "--bins"], cwd=REPO, check=True
        )
        subprocess.run([str(LAB / "build-fixture.sh"), str(OUT)], check=True)
    (OUT / "bin").mkdir(parents=True, exist_ok=True)
    binary = OUT / "bin" / "agentenv"
    staged = OUT / "bin" / "agentenv.staged"
    shutil.copyfile(REPO / "target" / "debug" / "agentenv", staged)
    staged.chmod(0o755)
    requirement = (
        f'designated => identifier "{IDENTIFIER}" and certificate leaf = H"{identity.lower()}"'
    )
    subprocess.run(
        ["codesign", "--force", "--sign", identity, "--identifier", IDENTIFIER,
         f"-r={requirement}", str(staged)],
        check=True,
        capture_output=True,
    )
    staged.replace(binary)
    return binary, REPO / "target" / "debug" / "test-probe", OUT / "AgentenvFixture.app"


class Lab:
    def __init__(self, binary: Path, probe: Path, app: Path, root: Path) -> None:
        self.binary = binary
        self.app = app
        self.root = root
        self.report = root / "report.json"
        self.marker = root / "resolving"
        expected = root / "expected"
        expected.write_text(SYNTHETIC, encoding="utf-8")
        self.expected = expected
        config = root / "config.toml"
        delayed = json.dumps(
            [str(probe), "--resolver-fixture", "delayed", SYNTHETIC, str(self.marker)],
            ensure_ascii=False,
        )
        config.write_text(
            "version = 1\n"
            'default_profile = "test"\n'
            '[profiles.test]\ndescription = "Test profile."\n'
            '[profiles.test.portal]\ndescription = "App login."\nkind = "login"\n'
            f'bundle_id = "{BUNDLE_ID}"\nwindow_title = "{WINDOW}"\n'
            'username = "lab-user"\npassword = "credential://restricted"\n'
            'fields = { username = "API key", password = "Password" }\n'
            '[credentials.restricted]\ndescription = "Saved login."\nprovider = "env"\n'
            'name = "AGENTENV_DESKTOP_FIXTURE"\nusages = ["fill"]\n'
            f'fill = {{ bundle_ids = ["{BUNDLE_ID}"] }}\n'
            '[credentials.denied]\ndescription = "Different destination."\nprovider = "env"\n'
            'name = "AGENTENV_DESKTOP_UNSET"\nusages = ["fill"]\n'
            'fill = { bundle_ids = ["dev.agentenv.absent"] }\n'
            '[credentials.fixture]\ndescription = "Synthetic fixture"\ninject_as = "FIXTURE"\n'
            'provider = "env"\nname = "AGENTENV_DESKTOP_FIXTURE"\n'
            '[credentials.junk]\ndescription = "Prior content"\ninject_as = "JUNK"\n'
            'provider = "env"\nname = "AGENTENV_DESKTOP_JUNK"\n'
            '[credentials.delayed]\ndescription = "Slow provider"\ninject_as = "DELAYED"\n'
            f'provider = "command"\nargv = {delayed}\n',
            encoding="utf-8",
        )
        self.env = dict(os.environ)
        self.env.update(
            AGENTENV_FILE=str(config),
            AGENTENV_NO_PROJECT="1",
            AGENTENV_DESKTOP_FIXTURE=SYNTHETIC,
            AGENTENV_DESKTOP_JUNK=JUNK,
        )
        self.env.pop("AGENTENV_RESPONSIBLE_SELF", None)
        self.pid = 0

    def agentenv(self, *args: str) -> subprocess.CompletedProcess[str]:
        run = subprocess.run(
            [str(self.binary), *args], env=self.env, capture_output=True, text=True, timeout=60
        )
        if SYNTHETIC.strip() in run.stdout or SYNTHETIC.strip() in run.stderr:
            fail(f"synthetic value leaked into CLI output for {args}")
        return run

    def state(self) -> dict[str, Any]:
        for _ in range(40):
            try:
                return json.loads(self.report.read_text(encoding="utf-8"))
            except (FileNotFoundError, json.JSONDecodeError):
                time.sleep(0.1)
        fail("the fixture did not write its report")
        raise AssertionError

    def settled(self) -> dict[str, Any]:
        time.sleep(0.6)
        return self.state()

    def launch(self) -> None:
        # A second fixture would make bundle-based selection ambiguous.
        if subprocess.run(["pgrep", "-x", "AgentenvFixture"], stdout=subprocess.DEVNULL, check=False).returncode == 0:
            fail("close the running AgentenvFixture before starting a new lab")
        subprocess.run(
            ["open", "-g", "-n", str(self.app), "--args", "--expected-file", str(self.expected),
             "--report", str(self.report)],
            check=True,
        )
        self.pid = self.state()["pid"]

    def quit(self) -> None:
        if self.pid:
            subprocess.run(["kill", str(self.pid)], check=False)

    def fill(self, credential: str, *target: str) -> subprocess.CompletedProcess[str]:
        return self.agentenv(
            "--json", "credential", "fill", credential, "--backend", "desktop", *target,
            "--timeout-ms", "15000",
        )


def expect_success(lab: Lab, name: str, credential: str, target: list[str], field: str,
                   effect: str) -> None:
    run = lab.fill(credential, *target)
    if run.returncode != 0:
        fail(f"{name}: exit {run.returncode}: {run.stderr.strip()}")
    outcome = json.loads(run.stdout)
    if outcome != {"version": 1, "backend": "desktop", "effect": effect}:
        fail(f"{name}: unexpected outcome {outcome}")
    state = lab.settled()
    if credential == "fixture" and not state[field]["matches"]:
        fail(f"{name}: the {field} field does not hold the exact value: {state[field]}")
    if state["active"]:
        fail(f"{name}: the fixture was activated")
    print(f"ok  {name}")


def expect_refusal(lab: Lab, name: str, credential: str, target: list[str], reason: str) -> None:
    before = lab.settled()
    run = lab.fill(credential, *target)
    after = lab.settled()
    if run.returncode != 8:
        fail(f"{name}: expected exit 8, got {run.returncode}: {run.stderr.strip()}")
    if run.stdout:
        fail(f"{name}: refusal wrote to stdout")
    if f"credential-fill: {reason}:" not in run.stderr:
        fail(f"{name}: expected reason {reason}: {run.stderr.strip()}")
    for field in ("api_key", "password"):
        if before[field] != after[field]:
            fail(f"{name}: the {field} field changed during a refusal")
    print(f"ok  {name} ({reason})")


def main() -> None:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--identity", help="SHA-1 of the signing identity (default: agentenv's)")
    options = parser.parse_args()
    if sys.platform != "darwin":
        fail("the macOS desktop lab runs on macOS only")
    binary, probe, app = build(options.skip_build, options.identity or signing_identity())

    with tempfile.TemporaryDirectory(prefix="agentenv-desktop-lab-") as directory:
        lab = Lab(binary, probe, app, Path(directory))
        listed = lab.agentenv("--json", "credential", "fill", "--capabilities")
        if listed.returncode != 0:
            fail(f"capabilities failed: {listed.stderr.strip()}")
        capabilities = json.loads(listed.stdout)
        desktop = capabilities["backends"]["desktop"]
        if "screen is locked" in desktop["detail"]:
            fail("unlock the screen before starting the desktop lab")
        if not desktop["available"]:
            lab.agentenv("credential", "fill", "--setup")
            print(
                f"macos_desktop_lab: enable {binary} under System Settings > Privacy & Security > "
                "Accessibility, then run the lab again",
                file=sys.stderr,
            )
            sys.exit(2)
        lab.launch()
        try:
            by_bundle = ["--expect-bundle-id", BUNDLE_ID]
            by_pid = ["--expect-pid", str(lab.pid)]
            api_key = ["--element-label", "API key"]
            password = ["--element-label", "Password"]

            expect_refusal(lab, "bundle policy rejects a mismatched pid", "denied",
                           by_pid + password, "permission")
            reference = lab.root / "report.json.reference"
            reference.write_text("lab-user", encoding="utf-8")
            login = lab.agentenv("--json", "credential", "fill", "--with", "portal")
            if login.returncode != 0 or json.loads(login.stdout)["effect"] != "fields-filled":
                fail(f"saved login failed: {login.stderr.strip()}")
            state = lab.settled()
            if not state["api_key"].get("unchanged") or not state["password"]["matches"] or state["active"]:
                fail("the background login did not deliver both fixture fields")
            reference.unlink()
            print("ok  saved login replaces both fields in the approved app")
            expect_success(lab, "value replaces a plain field by label", "junk",
                           by_bundle + api_key, "api_key", "field-filled")
            expect_success(lab, "value replaces a plain field by label", "fixture",
                           by_bundle + api_key, "api_key", "field-filled")
            expect_success(lab, "value fills a secure field by role", "fixture",
                           by_pid + ["--element-role", "secure-text-field"], "password",
                           "field-filled")
            expect_success(lab, "keys replace a plain field in a named window", "junk",
                           by_bundle + api_key + ["--window-title", WINDOW, "--input", "keys"],
                           "api_key", "input-sent")
            expect_success(lab, "keys replace a plain field in a named window", "fixture",
                           by_bundle + api_key + ["--window-title", WINDOW, "--input", "keys"],
                           "api_key", "input-sent")
            if lab.state()["focused"] != "api_key":
                fail("--input keys did not leave focus on the target")
            expect_success(lab, "value fills the focused element", "junk", by_bundle,
                           "api_key", "field-filled")
            expect_success(lab, "value fills the focused element", "fixture", by_bundle,
                           "api_key", "field-filled")

            # AppKit secure fields hide their length, so existing content
            # cannot be selected for replacement by keystrokes.
            expect_refusal(lab, "keys refuse a field that hides its length", "fixture",
                           by_bundle + password + ["--input", "keys"], "target-unfillable")
            expect_refusal(lab, "a button is not a text input", "fixture",
                           by_bundle + ["--element-label", "Not a text input"], "target-absent")
            expect_refusal(lab, "no element has the role", "fixture",
                           by_bundle + ["--element-role", "text-area"], "target-absent")
            expect_refusal(lab, "no application has the bundle id", "fixture",
                           ["--expect-bundle-id", "dev.agentenv.absent"] + api_key,
                           "target-absent")
            expect_refusal(lab, "no window has the title", "fixture",
                           by_bundle + api_key + ["--window-title", "Absent"], "target-absent")
            expect_refusal(lab, "a window with two text inputs is ambiguous", "fixture",
                           by_bundle + ["--window-title", WINDOW], "target-ambiguous")

            # The application moves focus after the first typed chunk.
            lab.fill("junk", *by_bundle, *api_key)
            lab.fill("junk", *by_bundle, *password)
            reference = lab.root / "report.json.reference"
            reference.write_text(JUNK, encoding="utf-8")
            (lab.root / "report.json.steal").write_text("steal", encoding="utf-8")
            run = lab.fill("fixture", *by_bundle, *api_key, "--input", "keys")
            state = lab.settled()
            reference.unlink()
            if run.returncode != 11 or "credential-fill: target-changed:" not in run.stderr:
                fail(f"focus steal: expected exit 11 target-changed, got {run.returncode}: "
                     f"{run.stderr.strip()}")
            if state["password"]["matches"] or state["api_key"]["matches"]:
                fail(f"focus steal: the whole value reached a field after focus moved: {state} "
                     f"exit {run.returncode}: {run.stderr.strip()}")
            if not state["password"].get("unchanged"):
                fail(f"focus steal: keys reached the newly focused field: {state}")
            print("ok  focus moved while typing is reported as uncertain (target-changed)")

            # SIGTERM during startup: to the parent alone, and to the whole
            # process group (parent and re-executed child), at delays that
            # land in the parent's startup and in the child's.
            for group, delay in ((False, 0.02), (False, 0.08), (True, 0.02), (True, 0.08)):
                lab.fill("junk", *by_bundle, *api_key)
                before = lab.settled()
                process = subprocess.Popen(
                    [str(binary), "--json", "credential", "fill", "delayed", "--backend",
                     "desktop", *by_bundle, *api_key, "--timeout-ms", "15000"],
                    env=lab.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                    start_new_session=group,
                )
                time.sleep(delay)
                if group:
                    os.killpg(process.pid, signal.SIGTERM)
                else:
                    process.terminate()
                stdout, stderr = process.communicate(timeout=30)
                after = lab.settled()
                scope = "process group" if group else "parent"
                if process.returncode != 8 or "credential-fill: cancelled:" not in stderr:
                    fail(f"startup SIGTERM to the {scope} after {delay}s: expected exit 8 "
                         f"cancelled, got {process.returncode}: {stderr.strip()}")
                if before["api_key"] != after["api_key"] or stdout:
                    fail(f"startup SIGTERM to the {scope}: the field changed or stdout was written")
                lab.marker.unlink(missing_ok=True)
            print("ok  SIGTERM during startup cancels before delivery (parent and process group)")

            # The element is replaced while the credential resolves.
            lab.agentenv("--json", "credential", "fill", "junk", "--backend", "desktop",
                         *by_bundle, *api_key)
            before = lab.settled()
            process = subprocess.Popen(
                [str(binary), "--json", "credential", "fill", "delayed", "--backend", "desktop",
                 *by_bundle, *api_key, "--timeout-ms", "15000"],
                env=lab.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            for _ in range(100):
                if lab.marker.exists():
                    break
                time.sleep(0.05)
            else:
                fail("the delayed provider never started")
            (lab.root / "report.json.swap").write_text("swap", encoding="utf-8")
            stdout, stderr = process.communicate(timeout=30)
            if SYNTHETIC.strip() in stdout + stderr:
                fail("synthetic value leaked during the swap case")
            after = lab.settled()
            if process.returncode != 8 or "credential-fill: target-changed:" not in stderr:
                fail(f"swap: expected target-changed, got {process.returncode}: {stderr.strip()}")
            if after["api_key"]["length"] != 0 or before["password"] != after["password"]:
                fail("swap: a field received input after the target changed")
            print("ok  a replaced element is refused (target-changed)")
        finally:
            lab.quit()
    print("macos_desktop_lab: all cases passed")


if __name__ == "__main__":
    main()
