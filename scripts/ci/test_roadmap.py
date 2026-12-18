"""MAR-135: each story appears once in docs/roadmap.md.

The roadmap merges as a union (.gitattributes): when two branches edit the same entry, a union merge
keeps both versions, so a story's entry can end up twice. This test catches that.
"""

import collections
import pathlib
import re
import unittest

ROADMAP = pathlib.Path(__file__).resolve().parents[2] / "docs" / "roadmap.md"
ENTRY = re.compile(r"^\s*- \[[ xX]\] \*\*([A-Z]+-\d+)\b", re.M)

# Already twice before MAR-135, from hand-resolved merges, each with two different texts. Which one
# stays is the roadmap owner's call; remove an id here once its entry is one again.
KNOWN = {"MAR-78", "MAR-79"}


def repeated(text: str) -> set[str]:
    counts = collections.Counter(ENTRY.findall(text))
    return {story for story, n in counts.items() if n > 1}


class RoadmapEntries(unittest.TestCase):
    def test_finds_a_repeated_entry(self):
        text = "- [ ] **MAR-1: a.**\n- [x] **MAR-2: b.**\n  - [ ] **MAR-1: a again.**\n"
        self.assertEqual(repeated(text), {"MAR-1"})

    def test_each_story_appears_once(self):
        found = repeated(ROADMAP.read_text(encoding="utf-8"))
        self.assertEqual(
            found - KNOWN,
            set(),
            "entries in docs/roadmap.md more than once (a union merge keeps both sides of an edited entry)",
        )
        self.assertEqual(
            KNOWN - found,
            set(),
            "these are once again now; take them out of KNOWN",
        )


if __name__ == "__main__":
    unittest.main()
