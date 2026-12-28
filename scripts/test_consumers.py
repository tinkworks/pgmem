#!/usr/bin/env python3
"""Tests of scripts/consumers.py (CI job `policy`): python3 scripts/test_consumers.py"""
import os
import tempfile
import unittest
from unittest import mock

import consumers


def junit(*cases):
    """A nextest report: (test, the elements in its testcase)."""
    body = "".join(f'<testcase name="{n}" classname="pgmig::it">{e}</testcase>' for n, e in cases)
    return f'<testsuites name="nextest-run"><testsuite name="pgmig::it">{body}</testsuite></testsuites>'


def shard(failing, passing, tag="failure"):
    """A failed corpus shard, as pgmig 0.2.2 prints it."""
    return (
        f"<{tag} message=\"thread 'corpus::shard_1' (943) panicked\">thread 'corpus::shard_1' (943) panicked at "
        "crates/pgmig/tests/it/corpus.rs:315:5:\ncorpus/pgmem_known_failures.txt is out of date.\n"
        f"newly failing: {failing}\nnow passing (remove them): {passing}\n== views/x (pgmem)\nplan differs</{tag}>"
    )


class Reports(unittest.TestCase):
    def test_corpus_cases_come_from_the_failed_shards(self):
        failed = consumers.failures(
            junit(
                ("corpus::shard_0", ""),
                ("corpus::shard_1", shard('["views/x"]', "[]") + shard('["views/x"]', "[]", "rerunFailure")),
                ("corpus::shard_2", shard("[]", '["data/b", "data/a"]')),
            )
        )
        self.assertEqual(consumers.corpus(failed), (["views/x"], ["data/a", "data/b"]))

    def test_a_shard_that_crashed_is_newly_failing_itself(self):
        failed = consumers.failures(junit(("corpus::shard_3", '<failure message="test timed out" type="test timeout"/>')))
        self.assertEqual(consumers.corpus(failed), (["corpus::shard_3"], []))

    def test_a_pass_on_a_retry_is_a_pass(self):
        self.assertEqual(consumers.failures(junit(("t", shard("[]", "[]", "flakyFailure")))), {})

    def test_a_report_without_tests_tells_nothing(self):
        with self.assertRaises(consumers.CantTell):
            consumers.failures(junit())

    def test_two_runs_are_compared_by_their_failed_tests(self):
        self.assertEqual(consumers.compare({"a": "", "b": ""}, {"b": "", "c": ""}), (["c"], ["a"]))

    def test_the_report_lists_both(self):
        text = consumers.report("T", "C.", ["x"], ["y", "z"], "Hint.")
        for line in ("**Newly failing: 1**", "- `x`", "**Newly passing: 2**", "- `y`", "- `z`", "Hint."):
            self.assertIn(line, text.splitlines())
        self.assertNotIn("Hint.", consumers.report("T", "C.", ["x"], [], "Hint."))


class Patch(unittest.TestCase):
    def test_the_requirement_takes_a_breaking_version(self):
        manifest = 'pgmem-x = { version = "0.2.1" }\npgmem = { version = "0.2.1", features = ["server"] }\n'
        self.assertEqual(
            consumers.require(manifest, "0.3.0"),
            'pgmem-x = { version = "0.2.1" }\npgmem = { version = "=0.3.0", features = ["server"] }\n',
        )

    def test_a_manifest_that_names_no_pgmem_tells_nothing(self):
        with self.assertRaises(consumers.CantTell):
            consumers.require('[dependencies]\nserde = "1"\n', "0.3.0")

    def test_a_consumer_that_keeps_the_released_pgmem_tells_nothing(self):
        released = '{"packages": [{"name": "pgmem", "manifest_path": "/registry/pgmem-0.2.2/Cargo.toml"}]}'
        with tempfile.TemporaryDirectory() as root:
            for name, text in (("pgmem", '[workspace.package]\nversion = "0.2.4"\n'), ("c", 'pgmem = { version = "0.2" }\n')):
                os.mkdir(os.path.join(root, name))
                with open(os.path.join(root, name, "Cargo.toml"), "w", encoding="utf-8") as fh:
                    fh.write(text)
            with mock.patch.object(consumers, "cargo", return_value=mock.Mock(returncode=0, stdout=released)):
                with self.assertRaisesRegex(consumers.CantTell, "registry"):
                    consumers.patch(os.path.join(root, "c"), os.path.join(root, "pgmem"))


class Runs(unittest.TestCase):
    def run_tests(self, code, report=None):
        """`run_tests` with a nextest that ends with `code` and writes `report`; an older report is there."""
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "target/nextest/ci/junit.xml")
            os.makedirs(os.path.dirname(path))
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(junit(("old", "")))

            def cargo(*_):
                if report:
                    with open(path, "w", encoding="utf-8") as fh:
                        fh.write(report)
                return mock.Mock(returncode=code)

            with mock.patch.object(consumers, "cargo", side_effect=cargo):
                return consumers.run_tests(root, [])

    def test_failed_tests_are_read_and_a_build_error_is_not_a_result(self):
        self.assertEqual(self.run_tests(0, junit(("t", ""))), {})
        self.assertEqual(list(self.run_tests(100, junit(("t", "<failure>x</failure>")))), ["t"])
        with self.assertRaises(consumers.Broken):
            self.run_tests(101)

    def test_an_older_report_is_not_read(self):
        with self.assertRaises(consumers.CantTell):
            self.run_tests(0)

    def test_an_exit_code_that_contradicts_the_report_tells_nothing(self):
        with self.assertRaises(consumers.CantTell):
            self.run_tests(100, junit(("t", "")))

    def test_a_mek_that_fails_on_its_own_release_is_not_a_regression(self):
        with mock.patch.object(consumers, "run_tests", side_effect=consumers.Broken("it doesn't build")):
            with self.assertRaises(consumers.CantTell):
                consumers.check("mek", "c", "p")

    def test_only_a_reason_turns_a_failure_into_a_warning(self):
        self.assertEqual(consumers.verdict(0, "", "why"), (0, ""))
        self.assertEqual(consumers.verdict(1, "x fails", ""), (1, "::error::x fails"))
        self.assertEqual(consumers.verdict(1, "x fails", "known"), (0, "::warning::x fails. Accepted: known"))


if __name__ == "__main__":
    unittest.main()
