#!/usr/bin/env python3
import json
import os
import re
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from pathlib import Path


def run(*args):
    return subprocess.run(args, check=True, text=True, capture_output=True).stdout


def tag_date(tag):
    return datetime.fromisoformat(
        run(
            "git",
            "for-each-ref",
            "--format=%(creatordate:iso-strict)",
            f"refs/tags/{tag}",
        ).strip()
    ).astimezone(timezone.utc)


def plain_text(value):
    value = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", value)
    return re.sub(r"[`*_]", "", value).strip()


def dependency_updates(pr):
    updates = []
    change_index = None
    for line in pr.get("body", "").splitlines():
        if "|" not in line:
            continue
        cells = [plain_text(cell) for cell in line.strip().strip("|").split("|")]
        if len(cells) < 2:
            continue
        header_change_index = next(
            (i for i, cell in enumerate(cells) if cell.casefold() == "change"),
            None,
        )
        if header_change_index is not None:
            change_index = header_change_index
            continue
        if change_index is None or len(cells) <= change_index:
            continue
        dependency = cells[0]
        if not dependency or re.fullmatch(r"[-: ]+", dependency):
            continue
        change = cells[change_index]
        versions = re.search(r"(\S+)\s*(?:->|→)\s*(\S+)", change)
        updates.append(
            {
                "dependency": dependency,
                "old": versions.group(1) if versions else None,
                "new": versions.group(2) if versions else None,
            }
        )

    if updates:
        return updates

    match = re.search(
        r"\bUpdate\s+(?:dependency\s+|devDependency\s+|peerDependency\s+|"
        r"optionalDependency\s+|rust crate\s+|npm package\s+|"
        r"github-action\s+|docker\s+)?(.+?)\s+to\s+v?(\S+)",
        pr.get("title", ""),
        re.IGNORECASE,
    )
    if match:
        return [
            {
                "dependency": plain_text(match.group(1)),
                "old": None,
                "new": match.group(2),
            }
        ]
    return []


def is_renovate(pr):
    author = pr.get("author", {}).get("login", "").casefold()
    return author.removeprefix("app/").startswith("renovate")


def main(output_path):
    repository = os.environ["GITHUB_REPOSITORY"]
    tag = os.environ["RELEASE_TAG"]
    previous = subprocess.run(
        ["git", "describe", "--tags", "--abbrev=0", f"{tag}^"],
        check=False,
        text=True,
        capture_output=True,
    )
    previous_tag = previous.stdout.strip() if previous.returncode == 0 else None

    notes_args = [
        "gh",
        "api",
        f"repos/{repository}/releases/generate-notes",
        "--method",
        "POST",
        "-f",
        f"tag_name={tag}",
    ]
    if previous_tag:
        notes_args.extend(["-f", f"previous_tag_name={previous_tag}"])
    release_notes = json.loads(run(*notes_args))["body"].rstrip()

    end = tag_date(tag)
    start = (
        tag_date(previous_tag)
        if previous_tag
        else datetime(1970, 1, 1, tzinfo=timezone.utc)
    )
    # GitHub's merged-date search can be unreliable for same-day tag ranges.
    # Expand the date search by one day, then apply exact tag timestamps below.
    search_start = (start - timedelta(days=1)).date().isoformat()
    search_end = (end + timedelta(days=1)).date().isoformat()
    search = f"merged:{search_start}..{search_end}"
    print(f"release range: {start.isoformat()} .. {end.isoformat()}", file=sys.stderr)
    print(f"PR search range: {search}", file=sys.stderr)
    prs = json.loads(
        run(
            "gh",
            "pr",
            "list",
            "--repo",
            repository,
            "--state",
            "merged",
            "--limit",
            "1000",
            "--search",
            search,
            "--json",
            "number,title,url,author,mergedAt,body",
        )
    )
    print(f"PR candidates returned: {len(prs)}", file=sys.stderr)
    prs = [
        pr
        for pr in prs
        if is_renovate(pr)
        and start < datetime.fromisoformat(pr["mergedAt"].replace("Z", "+00:00"))
        <= end
    ]
    print(f"Renovate PRs in exact range: {len(prs)}", file=sys.stderr)

    dependencies = defaultdict(lambda: {"versions": [], "prs": {}})
    unparsed_prs = []
    for pr in sorted(prs, key=lambda item: item["mergedAt"]):
        updates = dependency_updates(pr)
        if not updates:
            unparsed_prs.append(pr)
        for update in updates:
            dependency = dependencies[update["dependency"]]
            dependency["prs"][pr["number"]] = pr["url"]
            if update["old"] or update["new"]:
                dependency["versions"].append((update["old"], update["new"]))

    rows = []
    for name in sorted(dependencies, key=str.casefold):
        data = dependencies[name]
        changes = data["versions"]
        if changes:
            old = next((old for old, _ in changes if old), None)
            new = next((new for _, new in reversed(changes) if new), None)
            change = f"{old} → {new}" if old and new else (new or old)
        else:
            change = "—"
        links = ", ".join(
            f"[#{number}]({url})" for number, url in sorted(data["prs"].items())
        )
        rows.append(f"| {name} | {change} | {links} |")

    if unparsed_prs:
        links = ", ".join(
            f"[#{pr['number']}]({pr['url']})" for pr in unparsed_prs
        )
        rows.append(f"| Other dependency updates | — | {links} |")

    print(f"dependency table rows: {len(rows)}", file=sys.stderr)
    if rows:
        release_notes += (
            "\n\n## 📦 Dependency Updates\n\n"
            "| Dependency | Version change | Related PRs |\n"
            "| --- | --- | --- |\n"
            + "\n".join(rows)
        )

    Path(output_path).write_text(release_notes + "\n")


if __name__ == "__main__":
    main(sys.argv[1])
