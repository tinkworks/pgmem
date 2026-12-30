#!/usr/bin/env python3
"""Runs a consumer's tests on this pgmem and lists what newly fails and newly passes (workflow `Consumers`).

  scripts/consumers.py pgmig --consumer ../pgmig --pgmem .   # pgmig's corpus
  scripts/consumers.py mek --consumer ../mek --pgmem .       # mek's *_on_test_backend tests

`--consumer` is a checkout to throw away: its Cargo.toml and Cargo.lock change. pgmig's corpus is compared with its
own list of known pgmem failures; mek has no list, so its tests first run on the pgmem release its Cargo.lock names.

Exit 0: nothing newly fails. 1: something does, or the consumer no longer builds. 2: can't tell. With a reason in
$ACCEPT, 1 and 2 are a warning and exit 0. The lists go to stdout and to $GITHUB_STEP_SUMMARY.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
import xml.etree.ElementTree as ET

KNOWN = "corpus/pgmem_known_failures.txt"
NEXTEST = ["nextest", "run", "--cargo-profile", "ci", "--profile", "ci"]
TESTS = {
    "pgmig": ["-p", "pgmig", "--features", "shadow", "--test", "it", "-E", "test(/^corpus::/)"],
    "mek": ["-p", "mek", "--features", "postgres", "--test", "e2e", "-E", "test(/on_test_backend/)"],
}
# With one of these the tests would run on a real Postgres instead.
REAL_POSTGRES = ("PGMIG_TEST_DSN", "MEK_TEST_DATABASE_URL")
# What a corpus shard of pgmig prints when its cases and the list disagree (crates/pgmig/tests/it/corpus.rs).
SHARD = re.compile(r"^newly failing: \[(.*)\]\nnow passing \(remove them\): \[(.*)\]", re.M)


class CantTell(Exception):
    """Neither a pass nor a regression."""


class Broken(Exception):
    """The consumer doesn't build with this pgmem."""


def failures(junit):
    """{test: its failure's text} of a nextest JUnit report. A test that passed on a retry is not in it."""
    cases = list(ET.fromstring(junit).iter("testcase"))
    if not cases:
        raise CantTell("no test ran")
    failed = {}
    for case in cases:
        bad = [e for e in case if e.tag in ("failure", "error")]
        if bad:
            failed[case.get("name")] = "\n".join(e.text or e.get("message") or "" for e in bad)
    return failed


def corpus(failed):
    """(newly failing, newly passing) corpus cases, from the failed tests. A test that fails without the lists of
    `SHARD` (a crash, a timeout) is newly failing itself: its cases are unknown."""
    failing, passing = set(), set()
    for test, text in failed.items():
        lists = SHARD.search(text)
        if lists:
            failing.update(re.findall(r'"([^"]+)"', lists[1]))
            passing.update(re.findall(r'"([^"]+)"', lists[2]))
        else:
            failing.add(test)
    return sorted(failing), sorted(passing)


def compare(before, after):
    """(newly failing, newly passing) tests, from the failed tests of the two runs."""
    return sorted(set(after) - set(before)), sorted(set(before) - set(after))


def require(manifest, version):
    """The consumer's Cargo.toml asking for exactly `version`: Cargo ignores a patch the requirement doesn't take,
    as it would after a breaking release."""
    text, n = re.subn(r'(?m)^(pgmem = \{ version = ")[^"]+', rf"\g<1>={version}", manifest)
    if n != 1:
        raise CantTell(f"{n} lines of the consumer's Cargo.toml ask for pgmem, expected one")
    return text


def report(title, compared, failing, passing, hint=""):
    lines = [f"### {title}", "", compared, ""]
    for name, tests in (("Newly failing", failing), ("Newly passing", passing)):
        lines += [f"**{name}: {len(tests)}**", ""] + [f"- `{t}`" for t in tests] + ([""] if tests else [])
    if passing and hint:
        lines += [hint, ""]
    return "\n".join(lines)


def cargo(directory, *args, capture=False):
    env = {k: v for k, v in os.environ.items() if k not in REAL_POSTGRES}
    print("+ cargo", *args, file=sys.stderr, flush=True)
    return subprocess.run(["cargo", *args], cwd=directory, env=env, text=True, stdout=subprocess.PIPE if capture else None)


def run_tests(directory, args):
    """The failed tests of one nextest run."""
    junit = os.path.join(directory, "target/nextest/ci/junit.xml")
    if os.path.exists(junit):
        os.remove(junit)  # an older run's
    code = cargo(directory, *args).returncode
    if code == 101:
        raise Broken("it doesn't build")
    if code not in (0, 100) or not os.path.exists(junit):  # 100: tests failed
        raise CantTell(f"cargo nextest ended with exit code {code}")
    with open(junit, encoding="utf-8") as fh:
        failed = failures(fh.read())
    if bool(failed) != (code == 100):
        raise CantTell(f"cargo nextest ended with exit code {code}, but its report has {len(failed)} failed tests")
    return failed


def patch(consumer, pgmem):
    """Points the consumer's pgmem at the checkout `pgmem`; returns the cargo arguments that do it."""
    with open(os.path.join(pgmem, "Cargo.toml"), "rb") as fh:
        version = tomllib.load(fh)["workspace"]["package"]["version"]
    manifest = os.path.join(consumer, "Cargo.toml")
    with open(manifest, encoding="utf-8") as fh:
        text = require(fh.read(), version)
    with open(manifest, "w", encoding="utf-8") as fh:
        fh.write(text)
    crate = os.path.join(pgmem, "crates/pgmem")
    config = ["--config", f"patch.crates-io.pgmem.path={json.dumps(crate)}"]
    if cargo(consumer, "update", *config, "-p", "pgmem").returncode != 0:
        raise CantTell("cargo update failed")  # a conflict of versions, or the network
    out = cargo(consumer, "metadata", *config, "--locked", "--format-version", "1", capture=True)
    if out.returncode != 0:
        raise CantTell("cargo metadata failed")
    used = [p["manifest_path"] for p in json.loads(out.stdout)["packages"] if p["name"] == "pgmem"]
    if [os.path.realpath(p) for p in used] != [os.path.realpath(os.path.join(crate, "Cargo.toml"))]:
        raise CantTell(f"it would not test this pgmem but {used}")
    return config


def check(name, consumer, pgmem):
    """(newly failing, newly passing) of consumer `name`."""
    before = {}
    if name == "mek":
        try:
            before = run_tests(consumer, [*NEXTEST, "--locked", *TESTS[name]])
        except Broken as e:
            raise CantTell(f"on the pgmem release it uses, {e}") from e
    after = run_tests(consumer, [*NEXTEST, "--locked", *patch(consumer, pgmem), *TESTS[name]])
    return corpus(after) if name == "pgmig" else compare(before, after)


def head(directory):
    out = subprocess.run(["git", "-C", directory, "rev-parse", "--short=12", "HEAD"], text=True, capture_output=True)
    return out.stdout.strip() or "unknown"


def verdict(code, why, accept):
    """The exit code, and the line that says why."""
    if code == 0:
        return 0, ""
    if accept:
        return 0, f"::warning::{why}. Accepted: {accept}"
    return code, f"::error::{why}"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("name", choices=sorted(TESTS))
    parser.add_argument("--consumer", required=True, help="its checkout, which changes")
    parser.add_argument("--pgmem", required=True, help="the pgmem checkout to test")
    args = parser.parse_args()
    consumer, pgmem = os.path.abspath(args.consumer), os.path.abspath(args.pgmem)

    what = "corpus cases" if args.name == "pgmig" else "data-layer tests"
    title = f"{args.name}'s {what} on pgmem {head(pgmem)}"
    base = f"its `{KNOWN}`" if args.name == "pgmig" else "a run on the pgmem release its Cargo.lock names"
    compared = f"{args.name} at {head(consumer)}, compared with {base}."
    try:
        failing, passing = check(args.name, consumer, pgmem)
        hint = f"Delete the newly passing cases from pgmig's `{KNOWN}` when it takes the release." if args.name == "pgmig" else ""
        text = report(title, compared, failing, passing, hint)
        code, why = (1, f"{len(failing)} of {args.name}'s {what} newly fail") if failing else (0, "")
    except Broken as e:
        code, why = 1, f"{args.name} with this pgmem: {e}"
        text = f"### {title}\n\n{why}. See the job's log.\n"
    except CantTell as e:
        code, why = 2, f"can't tell for {args.name}: {e}"
        text = f"### {title}\n\n{why[0].upper()}{why[1:]}.\n"
    print(text)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as fh:
            fh.write(text + "\n")
    code, line = verdict(code, why, os.environ.get("ACCEPT", ""))
    if line:
        print(line)
    sys.exit(code)


if __name__ == "__main__":
    main()
