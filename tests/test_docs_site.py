#!/usr/bin/env python3
"""tools/docs_site/build.py renders docs/ as a site: the index's shelves are the navigation, links
between pages become links between HTML files, links out of docs/ go to GitHub, and images are
carried into the site."""

import html
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools" / "docs_site"))
import build  # noqa: E402

INDEX = """# Documentation

Intro.

## Get started

Read these first.

| Read | What it answers |
|---|---|
| [Start](start.md) | How do I `start`? |
| [Contributing](../CONTRIBUTING.md) | How do I help? |

## Empty shelf

Nothing here.
"""

START = """# Start here

First, the [concepts](deep/concepts.md#what-a-branch-is) and the [code](../crates/x/src/lib.rs).

## Install it

![mark](../assets/icon.svg)

```sh
by run "x"
```

| A | B |
|---|---|
| `one` | two |

## Install it
"""

CONCEPTS = """# Concepts

## What a branch is

A branch is [back](../start.md).
"""


class Site(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "docs" / "deep").mkdir(parents=True)
        (self.root / "crates" / "x" / "src").mkdir(parents=True)
        (self.root / "assets").mkdir()
        (self.root / "docs" / "README.md").write_text(INDEX)
        (self.root / "docs" / "start.md").write_text(START)
        (self.root / "docs" / "deep" / "concepts.md").write_text(CONCEPTS)
        (self.root / "crates" / "x" / "src" / "lib.rs").write_text("")
        (self.root / "CONTRIBUTING.md").write_text("# Contributing\n")
        (self.root / "assets" / "icon.svg").write_text("<svg/>")
        self.out = self.root / "site"
        self.missing = build.build(self.root, self.out)

    def tearDown(self):
        self.tmp.cleanup()

    def test_the_index_shelves_keep_their_rows_and_drop_empty_ones(self):
        shelves = build.parse_index(INDEX)
        self.assertEqual([s.title for s in shelves], ["Get started"])
        self.assertEqual(shelves[0].intro, "Read these first.")
        self.assertEqual([e.href for e in shelves[0].entries], ["start.md", "../CONTRIBUTING.md"])

    def test_every_page_renders_and_nothing_is_missing(self):
        self.assertEqual(self.missing, [])
        for name in ("index.html", "start.html", "deep/concepts.html", "404.html", "site.css", "site.js"):
            self.assertTrue((self.out / name).exists(), name)

    def test_links_between_pages_point_at_html_and_keep_their_anchor(self):
        start = (self.out / "start.html").read_text()
        self.assertIn('href="deep/concepts.html#what-a-branch-is"', start)
        concepts = (self.out / "deep" / "concepts.html").read_text()
        self.assertIn('href="../start.html"', concepts)
        self.assertIn('id="what-a-branch-is"', concepts)

    def test_a_link_out_of_docs_goes_to_github_and_an_image_is_copied(self):
        start = (self.out / "start.html").read_text()
        self.assertIn(f'href="{build.REPO_URL}/blob/main/crates/x/src/lib.rs"', start)
        self.assertIn('src="_files/assets/icon.svg"', start)
        self.assertTrue((self.out / "_files" / "assets" / "icon.svg").exists())

    def test_a_repeated_heading_gets_the_github_suffix(self):
        start = (self.out / "start.html").read_text()
        self.assertIn('id="install-it"', start)
        self.assertIn('id="install-it-1"', start)

    def test_code_gets_a_copy_button_and_tables_a_scroll_box(self):
        start = (self.out / "start.html").read_text()
        self.assertIn('<span class="lang">shell</span><button type="button" class="copy" data-copy>', start)
        self.assertIn('<div class="table"><table>', start)

    def test_the_sidebar_marks_the_current_page_and_the_landing_lists_the_shelf(self):
        start = (self.out / "start.html").read_text()
        self.assertIn('<a href="start.html" aria-current="page">Start</a>', start)
        landing = (self.out / "index.html").read_text()
        self.assertIn("Read these first.", landing)
        self.assertIn("How do I start?", landing, "inline Markdown is stripped from the answer")

    def test_homepage_links_directly_to_the_model_free_comparison(self):
        docs = self.root / "docs"
        (docs / "README.md").write_text(INDEX.replace("start.md", "getting-started.md"))
        (docs / "start.md").rename(docs / "getting-started.md")
        (docs / "getting-started.md").write_text("# Start\n\n## Compare two patches without a model\n")
        (docs / "deep" / "concepts.md").write_text("# Concepts\n")
        self.assertEqual(build.build(self.root, self.out), [])
        landing = (self.out / "index.html").read_text()
        self.assertIn('href="getting-started.html#compare-two-patches-without-a-model"', landing)
        self.assertIn("sh examples/compare-local.sh", landing)
        self.assertIn("--no-setup", landing)
        self.assertIn("export PATH=&quot;$HOME/.local/bin:$PATH&quot;\nby --version", landing)

    def test_a_landing_link_leads_to_the_list_when_the_page_does_not_exist(self):
        landing = (self.out / "index.html").read_text()
        self.assertIn('<a class="more" href="#docs">How to run a server</a>', landing)
        self.assertIn('id="docs"', landing)

    def test_the_fonts_come_with_the_site_and_nothing_loads_from_another_host(self):
        css = (self.out / "site.css").read_text()
        urls = re.findall(r"url\(([^)]+)\)", css)
        self.assertTrue(urls)
        for url in urls:
            self.assertTrue((self.out / url).is_file(), url)
        for name in ("Schibsted-Grotesk", "Commit-Mono"):
            notice = (self.out / "fonts" / f"LICENSE-{name}.txt").read_text()
            self.assertIn("SIL Open Font License", notice)

    def test_the_search_index_has_each_page_and_its_sections(self):
        index = json.loads((self.out / "search.json").read_text())
        by_url = {page["u"]: page for page in index}
        self.assertEqual(set(by_url), {"start.html", "deep/concepts.html"})
        self.assertEqual(by_url["start.html"]["s"], "Get started")
        self.assertEqual(by_url["deep/concepts.html"]["h"][0][:2], ["What a branch is", "what-a-branch-is"])
        self.assertIn("A branch is back.", by_url["deep/concepts.html"]["h"][0][2])

    def test_a_dead_link_is_reported(self):
        (self.root / "docs" / "start.md").write_text("# Start\n\nSee [gone](gone.md).\n")
        missing = build.build(self.root, self.out)
        self.assertEqual(missing, ["docs/start.md: gone.md"])

    def test_paths_land_where_github_pages_serves_them(self):
        self.assertEqual(build.out_path(PurePosixPath("docs/a/README.md")), PurePosixPath("a/index.html"))
        self.assertEqual(build.relative(PurePosixPath("b.html"), PurePosixPath("a/c.html")), "../b.html")


class RealDocs(unittest.TestCase):
    """The landing page's claims, against the docs and the catalog of this checkout."""

    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        cls.out = Path(tmp.name) / "site"
        cls.missing = build.build(ROOT, cls.out)
        cls.landing = (cls.out / "index.html").read_text()
        cls.commands = [
            html.unescape(re.sub(r"<[^>]+>", "", code)).replace("\\\n", "")
            for code in re.findall(r"<pre><code>(.*?)</code></pre>", cls.landing, re.S)
        ]

    def test_the_repository_docs_build_with_no_dead_links(self):
        self.assertEqual(self.missing, [])

    def test_every_landing_link_reaches_a_page_and_its_heading(self):
        for name, (page, heading) in build.LANDING_LINKS.items():
            target = self.out / build.out_path(PurePosixPath("docs", page))
            self.assertTrue(target.is_file(), f"{name}: {page}")
            if heading:
                self.assertIn(f'id="{heading}"', target.read_text(), f"{name}: {page}#{heading}")
        for ident in re.findall(r'href="(?:index\.html)?#([^"]+)"', self.landing):
            self.assertIn(f'id="{ident}"', self.landing)

    def test_every_link_out_of_the_landing_page_exists(self):
        repository = f"{build.REPO_URL}/blob/main/"
        for href in re.findall(r'<a [^>]*href="([^"#]+)', self.landing):
            if href.startswith(repository):
                self.assertTrue((ROOT / href.removeprefix(repository)).exists(), href)
            elif "://" not in href:
                self.assertTrue((self.out / href).is_file(), href)

    def test_every_command_on_the_landing_page_is_in_the_reference(self):
        reference = (ROOT / "docs" / "cli-reference.md").read_text()
        inline = re.findall(r"<code>(by [^<]+)</code>", self.landing)
        lines = [line for block in self.commands for line in block.splitlines()] + inline
        checked = 0
        for line in lines:
            match = re.match(r"by ([a-z]+)", line)
            if not match:
                continue
            if match[1] == "serve":  # the server's own parser, which the reference does not list
                self.assertIn(line, (ROOT / "docs" / "surfaces.md").read_text())
                continue
            section = reference.split(f"\n## `by {match[1]}`\n", 1)
            self.assertEqual(len(section), 2, line)
            options = section[1].split("\n## ", 1)[0]
            for flag in re.findall(r"--[a-z-]+", re.sub(r'"[^"]*"', "", line)):
                self.assertRegex(options, rf"{flag}\b", line)
            checked += 1
        self.assertGreaterEqual(checked, 8)

    def test_a_copy_button_never_merges_before_the_reader_has_looked(self):
        for block in self.commands:
            commands = [line for line in block.splitlines() if re.match(r"by [a-z]", line)]
            self.assertLessEqual(len(commands), 1, block)

    def test_every_agent_the_landing_page_names_has_a_driver(self):
        section = self.landing.split('id="your-agents"', 1)[1].split("</ul>", 1)[0]
        agents = re.findall(r"<li[^>]*>([^<]+)</li>", section)
        self.assertGreater(len(agents), 3)
        matrix = (ROOT / "docs" / "compatibility.md").read_text()
        for agent in agents:
            # Name, then a profile: a harness without a driver has a dash there.
            self.assertRegex(matrix, rf"(?m)^\| {re.escape(agent)} \(`[a-z-]+`\) \| `")

    def test_the_landing_page_quotes_a_recorded_run(self):
        self.assertIn("finished the job for $0.40", self.landing)
        self.assertIn("$0.40 reported in all", (ROOT / "docs" / "dogfood" / "round8" / "README.md").read_text())


if __name__ == "__main__":
    unittest.main()
