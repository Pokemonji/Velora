"""Check repository-relative inline Markdown links from the project root."""
import re
from pathlib import Path

errors = []
root = Path.cwd().resolve()
for page in root.rglob("*.md"):
    for link in re.findall(r"\]\(([^)]+)\)", page.read_text(encoding="utf-8")):
        path = link.partition("#")[0]
        if not path or "://" in path or path.startswith("mailto:"):
            continue
        target = (page.parent / path).resolve()
        if not target.is_relative_to(root) or not target.exists():
            errors.append(f"{page.relative_to(root)} -> {link}")
if errors:
    raise SystemExit("\n".join(errors))
print("Local Markdown links passed")
