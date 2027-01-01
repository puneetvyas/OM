"""Refresh the offline reference index in docs/design-visual.html. No dependencies."""
import argparse
import html
from pathlib import Path
import re

DOCS = Path(__file__).resolve().parents[1] / "docs"
BLUEPRINT = DOCS / "design-visual.html"
START = "<!-- BEGIN generated references -->"
END = "<!-- END generated references -->"


def records(source):
    heading = ""
    for line in (DOCS / source).read_text(encoding="utf-8").splitlines():
        if line.startswith(("## ", "### ")):
            heading = line.lstrip("# ")
        if not re.match(r"^\| (?:\*\*)?[A-Z]+-\d+\b", line):
            continue
        cells = [c.strip().replace("**", "").replace("\\|", "|").replace("`", "")
                 for c in re.split(r"(?<!\\)\|", line.strip("|"))]
        key, *fields = cells
        if source == "DECISIONS.md" and not key.startswith("ADR-"):
            continue
        yield key, heading, " · ".join(fields)


def generate():
    items = {}
    for source in ("spec/functional-specification.md", "DECISIONS.md"):
        for key, heading, description in records(source):
            if key in items:
                raise ValueError(f"Duplicate ID {key}")
            if key.startswith("ADR-"):
                heading = "Architecture decision"
            text = re.sub(r"\[([^]]+)\]\([^)]+\)", r"\1", description)
            items[key] = (f'<article id="ref-{key}"><h3><a href="#ref-{key}">{key}</a>'
                          f' · {html.escape(heading)}</h3><p>{html.escape(text)}</p></article>')
    if not {"INT-1", "RSK-11", "ADR-27", "ACT-12"} <= items.keys():
        raise ValueError("Unexpected requirements or decision format")
    return "\n".join(items.values())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    before = BLUEPRINT.read_text(encoding="utf-8")
    prefix, rest = before.split(START)
    _, suffix = rest.split(END)
    after = prefix + START + "\n" + generate() + "\n" + END + suffix
    if args.check and before != after:
        raise SystemExit("Stale index. Run python3 scripts/blueprint_index.py")
    if not args.check:
        BLUEPRINT.write_text(after, encoding="utf-8")
