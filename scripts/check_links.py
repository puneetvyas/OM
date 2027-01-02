"""Check that relative links and heading anchors in the Markdown files lead somewhere. No dependencies."""
from pathlib import Path
import re
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
FENCE = re.compile(r"^\s*```.*?^\s*```", re.M | re.S)
LINK = re.compile(r"\]\(([^)\s]+)\)")


def anchors(path):
    text = path.read_text(encoding="utf-8")
    if path.suffix == ".html":
        return set(re.findall(r'\bid="([^"]+)"', text))
    found = set()
    for heading in re.findall(r"^#{1,6} (.+)$", FENCE.sub("", text), re.M):
        heading = re.sub(r"\[([^]]+)\]\([^)]+\)", r"\1", heading)
        slug = re.sub(r"[^\w\- ]", "", heading.strip().lower()).replace(" ", "-")
        unique, n = slug, 0
        while unique in found:
            n += 1
            unique = f"{slug}-{n}"
        found.add(unique)
    return found


def problems():
    # `.om` holds local data that Git ignores, such as review prompts that quote these documents.
    skipped = {"target", "node_modules", ".git", ".om"}
    for source in sorted(ROOT.rglob("*.md")):
        if skipped & set(source.relative_to(ROOT).parts):
            continue
        for target in LINK.findall(FENCE.sub("", source.read_text(encoding="utf-8"))):
            if re.match(r"[a-z]+:", target):
                continue
            name, _, anchor = target.partition("#")
            path = (source.parent / unquote(name)).resolve() if name else source
            if not path.exists():
                yield f"{source.relative_to(ROOT)}: {target} does not exist"
            elif anchor and path.suffix in (".md", ".html") and anchor not in anchors(path):
                yield f"{source.relative_to(ROOT)}: {target} has no such heading"


if __name__ == "__main__":
    found = list(problems())
    print("\n".join(found) or "All links lead somewhere.")
    raise SystemExit(bool(found))
