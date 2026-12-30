#!/usr/bin/env python3
"""Tests of scripts/changelog_cut.py (CI job `policy`): python3 scripts/test_changelog_cut.py"""
import unittest

from changelog_cut import cut

OLD = "## [0.1.0] - 2026-01-01\n\n### Added\n\n- First.\n"


def changelog(unreleased, rest=OLD):
    return f"# Changelog\n\n## [Unreleased]\n\n{unreleased}{rest}"


RELEASED = changelog("### Added\n\n- A.\n  - Part of A.\n- B.\n\n### Fixed\n\n- C.\n\n")


class Cut(unittest.TestCase):
    def test_everything_moves_when_main_has_nothing_newer(self):
        text, changed = cut(RELEASED, RELEASED, "0.2.0", "2026-02-01")
        section = "### Added\n\n- A.\n  - Part of A.\n- B.\n\n### Fixed\n\n- C.\n\n"
        self.assertEqual(text, changelog("", f"## [0.2.0] - 2026-02-01\n\n{section}{OLD}"))
        self.assertEqual(changed, [])

    def test_entries_merged_after_the_release_stay_unreleased(self):
        main = changelog(
            "### Added\n\n- A.\n  - Part of A.\n- B.\n\n### Changed\n\n- New change.\n\n### Fixed\n\n- New fix.\n- C.\n\n"
        )
        text, changed = cut(main, RELEASED, "0.2.0", "2026-02-01")
        later = "### Changed\n\n- New change.\n\n### Fixed\n\n- New fix.\n\n"
        section = "### Added\n\n- A.\n  - Part of A.\n- B.\n\n### Fixed\n\n- C.\n\n"
        self.assertEqual(text, changelog(later, f"## [0.2.0] - 2026-02-01\n\n{section}{OLD}"))
        self.assertEqual(changed, [])

    def test_an_entry_extended_after_the_release_keeps_its_released_wording_there(self):
        text, changed = cut(RELEASED.replace("- C.", "- C. And D."), RELEASED, "0.2.0", "2026-02-01")
        unreleased, released = text.split("## [0.2.0]")
        self.assertIn("### Fixed\n\n- C. And D.\n", unreleased)
        self.assertIn("### Fixed\n\n- C.\n", released)
        self.assertEqual(changed, ["- C."])

    def test_a_part_added_to_an_entry_counts_as_a_change(self):
        main = RELEASED.replace("  - Part of A.\n", "  - Part of A.\n  - Later part.\n")
        text, changed = cut(main, RELEASED, "0.2.0", "2026-02-01")
        self.assertNotIn("Later part", text.split("## [0.2.0]")[1])
        self.assertEqual(changed, ["- A.\n  - Part of A."])

    def test_a_second_cut_changes_nothing(self):
        once, _ = cut(RELEASED, RELEASED, "0.2.0", "2026-02-01")
        self.assertEqual(cut(once, RELEASED, "0.2.0", "2026-02-02"), (once, []))

    def test_a_release_without_entries_changes_nothing(self):
        main = changelog("### Fixed\n\n- New fix.\n\n")
        self.assertEqual(cut(main, changelog(""), "0.2.0", "2026-02-01"), (main, []))

    def test_no_unreleased_section_is_an_error(self):
        with self.assertRaises(ValueError):
            cut(OLD, RELEASED, "0.2.0", "2026-02-01")


if __name__ == "__main__":
    unittest.main()
