"""Refresh the table of requirements and decisions in docs/design-visual.html. No dependencies."""
import argparse
import html
from pathlib import Path
import re

DOCS = Path(__file__).resolve().parents[1] / "docs"
BLUEPRINT = DOCS / "design-visual.html"
START = "<!-- BEGIN generated references -->"
END = "<!-- END generated references -->"

# Decisions whose title does not name a phase. A new ADR names its phase in the title.
ADR_PHASES = {
    **dict.fromkeys(("ADR-01", "ADR-02", "ADR-03", "ADR-04", "ADR-05", "ADR-06"), "Baseline"),
    **dict.fromkeys(("ADR-07", "ADR-08", "ADR-11"), "Phase 1A"),
    **dict.fromkeys(("ADR-10", "ADR-12"), "Phase 1A / 1D"),
    **dict.fromkeys(("ADR-09", "ADR-13"), "Phase 1D"),
}


def split_cells(line):
    cells = re.split(r"(?<!\\)\|", line.strip().strip("|"))
    cells = [c.strip().replace("**", "").replace("\\|", "|").replace("`", "") for c in cells]
    return [re.sub(r"\[([^]]+)\]\([^)]+\)", r"\1", c) for c in cells]


def records(source):
    """Yield (id, section heading, column names, other cells) for every table row with an ID."""
    heading, columns = "", []
    for line in (DOCS / source).read_text(encoding="utf-8").splitlines():
        if line.startswith(("## ", "### ")):
            heading = line.lstrip("# ")
        if re.match(r"^\| ID\b", line):
            columns = split_cells(line)[1:]
        if re.match(r"^\| (?:\*\*)?[A-Z]+-\d+\b", line):
            key, *fields = split_cells(line)
            if source != "DECISIONS.md" or key.startswith("ADR-"):
                yield key, heading, columns, fields


def adr_phase(key, title):
    if key in ADR_PHASES:
        return ADR_PHASES[key]
    phase = re.search(r"Phase \d[A-Z]", title)
    if not phase:
        raise ValueError(f"{key} must name its phase in the title, such as (Phase 1D)")
    return phase[0]


def row(key, heading, columns, fields):
    if key.startswith("ADR-"):
        title, *rationale = fields
        kind, colour, label = "adr", "purple", "ADR"
        heading, chip = "Architecture decision", adr_phase(key, title)
        text = f"<strong>{html.escape(title)}</strong> — {html.escape(' · '.join(rationale))}"
    else:
        if key.startswith("ACT-"):
            kind, colour, label, chip = "acceptance", "amber", "Acceptance", "Phase 1F / R1"
        else:
            kind, colour, label, chip = "requirement", "blue", "Requirement", "All Releases"
        if columns and columns[-1] == "Release":
            *fields, chip = fields
        text = html.escape(" · ".join(fields))
    return (f'<tr id="ref-{key}" data-kind="{kind}"><td><a href="#ref-{key}">{key}</a></td>'
            f'<td><span class="tag tag-{colour}">{label}</span>'
            f'<span class="ref-cat">{html.escape(heading)}</span></td>'
            f'<td><span class="chip">{html.escape(chip)}</span></td><td>{text}</td></tr>')


def generate():
    items = {}
    for source in ("spec/functional-specification.md", "DECISIONS.md"):
        for key, *rest in records(source):
            if key in items:
                raise ValueError(f"Duplicate ID {key}")
            items[key] = row(key, *rest)
    if not {"INT-1", "RSK-11", "ADR-27", "ACT-12"} <= items.keys():
        raise ValueError("Unexpected requirements or decision format")
    return "\n".join(items.values())


def check_adr_range(page, rows):
    """The hand-written parts name the range of decisions. Stop if one was left behind."""
    last = max(int(n) for n in re.findall(r'id="ref-ADR-(\d+)"', rows))
    baseline = sum(phase == "Baseline" for phase in ADR_PHASES.values())
    for named in re.findall(r"ADR-01\.\.(\d+)", page):
        if int(named) not in (baseline, last):
            raise SystemExit(f"{BLUEPRINT.name} says ADR-01..{named}, but the last is ADR-{last}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if the table is out of date")
    args = parser.parse_args()
    before = BLUEPRINT.read_text(encoding="utf-8")
    prefix, rest = before.split(START)
    _, suffix = rest.split(END)
    rows = generate()
    check_adr_range(prefix + suffix, rows)
    after = prefix + START + "\n" + rows + "\n" + END + suffix
    if args.check and before != after:
        raise SystemExit("Stale index. Run python3 scripts/blueprint_index.py")
    if not args.check:
        BLUEPRINT.write_text(after, encoding="utf-8")
