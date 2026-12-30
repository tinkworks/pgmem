#!/usr/bin/env python3
"""Fails when mek/pull-request.js and ci-verdict.toml disagree (CI job `policy`; needs node).

mek reads its paths from the call of `plan()`, not from ci-verdict.toml, so they are copied by hand.
This runs the pipeline with stand-ins for mek's functions, compares what it gives `plan`, and checks that
`lockRules` runs only when `plan` says `rust`.
"""
import json
import os
import subprocess
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PIPELINE = "mek/pull-request.js"

# Reads the pipeline on stdin; prints the calls it makes, `plan` answering RUST for `rust`.
RUN = """
const source = require("fs").readFileSync(0, "utf8");
const rust = process.argv[1] === "true";
const calls = [];
const stub = (name, answer) => async (options = {}) => { calls.push([name, options]); return answer; };
const AsyncFunction = (async () => {}).constructor;
new AsyncFunction("plan", "repoRules", "lockRules", source)(
  stub("plan", { rust }), stub("repoRules"), stub("lockRules"),
).then(() => console.log(JSON.stringify(calls)), (e) => { console.error(String(e)); process.exit(1); });
"""


def calls(rust):
    with open(os.path.join(ROOT, PIPELINE), encoding="utf-8") as fh:
        ran = subprocess.run(["node", "-e", RUN, json.dumps(rust)], stdin=fh, capture_output=True, text=True)
    if ran.returncode != 0:
        sys.exit(f"{PIPELINE}: {ran.stderr.strip()}")
    return json.loads(ran.stdout)


def main():
    with open(os.path.join(ROOT, "ci-verdict.toml"), "rb") as fh:
        config = tomllib.load(fh)
    problems = []
    for rust in (True, False):
        made = calls(rust)
        plans = [options for name, options in made if name == "plan"]
        if plans != [config]:
            problems.append(f"`plan` must be called once, with what ci-verdict.toml says: {config}\n  got: {plans}")
        locks = [options.get("when") for name, options in made if name == "lockRules"]
        if locks != [rust]:
            problems.append(f"`lockRules` must be called once, with `when: rust` ({rust}); got: {locks}")
    if problems:
        sys.exit("\n".join(f"{PIPELINE}: {p}" for p in dict.fromkeys(problems)))
    print(f"ok: {PIPELINE} plans from the paths of ci-verdict.toml")


if __name__ == "__main__":
    main()
