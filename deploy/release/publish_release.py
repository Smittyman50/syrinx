#!/usr/bin/env python3
"""Publish a release page with its programs on Gitea and GitHub, with notes from CHANGELOG.md.

Run by .gitea/workflows/release.yaml when a version tag is pushed. It reads the changelog and
the version as they are at the tag. A page stays a draft until its files are on it. If the
page is there already, its notes and files are replaced, so it's safe to run again. Links to
files in the changelog, such as README.md, point at that file at that tag on the platform the
page is on.

--check only checks that the tag, Cargo.toml and the changelog name the same version, and
prints the notes.

Environment: RELEASE_TAG, GITEA_URL, GITEA_REPO, GITEA_TOKEN, and for GitHub GITHUB_REPO and
GITHUB_TOKEN (GITHUB_REPO empty = no GitHub page). Only Python's standard library is needed.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

TAG = re.compile(r"v(\d+\.\d+\.\d+)")


class ReleaseError(Exception):
    """Something to fix before this release can be published."""


def git(repo_dir: str, *args: str) -> str:
    p = subprocess.run(["git", "-C", repo_dir, *args], capture_output=True, encoding="utf-8")
    if p.returncode:
        raise ReleaseError(f"git {' '.join(args)}: {p.stderr.strip()}")
    return p.stdout


def version_of(tag: str) -> str:
    m = TAG.fullmatch(tag)
    if not m:
        raise ReleaseError(f"{tag!r} isn't a release tag (expected something like v0.2.0)")
    return m[1]


def notes_for(changelog: str, version: str) -> str:
    """The changelog's section for a version, without its heading."""
    m = re.search(rf"^## \[?{re.escape(version)}\]?(?:[ \t][^\n]*)?\n(.*?)(?=^## |\Z)",
                  changelog.replace("\r\n", "\n"), re.M | re.S)
    if not m or not m[1].strip():
        raise ReleaseError(f"CHANGELOG.md at that tag has no notes for {version}")
    return m[1].strip()


def link_files(notes: str, base: str) -> str:
    """Links to files in the repository become links to them under base. Full addresses
    (https:, mailto:), links within the page (#...) and absolute paths are left alone."""
    return re.sub(r"\]\((?![a-zA-Z][a-zA-Z0-9+.-]*:|[#/])(?:\./)?([^)\s]+)",
                  lambda m: f"]({base}/{m[1]}", notes)


def checksums(files: list[Path]) -> str:
    lines = [f"{hashlib.sha256(f.read_bytes()).hexdigest()} *{f.name}" for f in files]
    return "SHA-256:\n```\n" + "\n".join(lines) + "\n```"


def call(method: str, url: str, token: str, body: dict | bytes | None = None):
    """The decoded answer, or None for a 404 to a GET and for an answer without content."""
    is_file = isinstance(body, bytes)
    data = body if is_file or body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, method=method, data=data)
    req.add_header("Authorization", f"token {token}")
    req.add_header("Accept", "application/json")
    req.add_header("Content-Type", "application/octet-stream" if is_file else "application/json")
    req.add_header("User-Agent", "syrinx-release")
    try:
        with urllib.request.urlopen(req, timeout=300 if is_file else 30) as r:
            answer = r.read()
            return json.loads(answer) if answer else None
    except urllib.error.HTTPError as e:
        if e.code == 404 and method == "GET":
            return None
        detail = e.read().decode(errors="replace")[:500]
        raise ReleaseError(f"{method} {url} answered {e.code}: {detail}") from None
    except OSError as e:  # URLError and timeouts
        raise ReleaseError(f"{method} {url} failed: {getattr(e, 'reason', e)}") from None


def find_release(api: str, token: str, tag: str) -> dict | None:
    """The tag's release, or a draft that an earlier run left behind."""
    release = call("GET", f"{api}/releases/tags/{urllib.parse.quote(tag, safe='')}", token)
    if release:
        return release
    recent = call("GET", f"{api}/releases?per_page=50&limit=50", token) or []
    return next((r for r in recent if r["draft"] and r["tag_name"] == tag), None)


def publish(api: str, token: str, tag: str, title: str, notes: str, files: list[Path],
            upload_to: str | None = None, extra: dict | None = None) -> str:
    """Create the tag's release with its files, or update it. Returns its address."""
    body = {"tag_name": tag, "name": title, "body": notes, "prerelease": False}
    release = find_release(api, token, tag) or call("POST", f"{api}/releases", token, {**body, "draft": True})
    page = f"{api}/releases/{release['id']}"
    there = {a["name"]: a["id"] for a in release.get("assets") or []}
    for file in files:
        if file.name in there:
            # Gitea has the asset below its release, GitHub next to it.
            where = f"{page}/assets" if upload_to is None else f"{api}/releases/assets"
            call("DELETE", f"{where}/{there[file.name]}", token)
        content = file.read_bytes()
        base = f"{page}/assets" if upload_to is None else f"{upload_to}/releases/{release['id']}/assets"
        done = call("POST", f"{base}?name={urllib.parse.quote(file.name)}", token, content)
        if done["size"] != len(content):
            raise ReleaseError(f"{file.name} arrived with {done['size']} of its {len(content)} bytes")
    return call("PATCH", page, token, {**body, "draft": False, **(extra or {})})["html_url"]


def wait_for_tag(api: str, token: str, tag: str, sha: str, seconds: float, every: float = 10) -> None:
    """Wait for the mirror to bring the tag to GitHub. Without this, GitHub would make a tag
    of its own, on whatever its main branch is at."""
    deadline = time.monotonic() + seconds
    while True:
        ref = call("GET", f"{api}/git/ref/tags/{urllib.parse.quote(tag, safe='')}", token)
        if ref:
            if ref["object"]["sha"] != sha:
                raise ReleaseError(f"{tag} on GitHub isn't the same tag as on Gitea")
            return
        if time.monotonic() >= deadline:
            raise ReleaseError(f"{tag} hasn't reached GitHub (or the token can't read the "
                               "repository). Once it's there, run the Release workflow again")
        time.sleep(every)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--repo-dir", default=".", help="a checkout that has the tag")
    ap.add_argument("--files", type=Path, help="the folder with the programs to put on the pages")
    ap.add_argument("--wait", type=float, default=900, help="seconds to wait for the tag on GitHub")
    ap.add_argument("--check", action="store_true", help="check and print the notes, publish nothing")
    args = ap.parse_args(argv)
    env = os.environ.get
    tag = env("RELEASE_TAG", "")
    gitea_url, gitea_repo = env("GITEA_URL", "").rstrip("/"), env("GITEA_REPO", "")
    hub_repo, hub_token = env("GITHUB_REPO", ""), env("GITHUB_TOKEN", "")
    hub_api = env("GITHUB_REST_URL", "https://api.github.com").rstrip("/")
    hub_uploads = env("GITHUB_UPLOADS_URL", "https://uploads.github.com").rstrip("/")
    try:
        version = version_of(tag)
        cargo = tomllib.loads(git(args.repo_dir, "show", f"{tag}:Cargo.toml"))["package"]["version"]
        if cargo != version:
            raise ReleaseError(f"the tag says {version}, but Cargo.toml at that tag says {cargo}")
        notes = notes_for(git(args.repo_dir, "show", f"{tag}:CHANGELOG.md"), version)
        if args.check:
            print(notes)
            return 0
        files = sorted(f for f in args.files.iterdir() if f.is_file()) if args.files else []
        if not files:
            raise ReleaseError("there are no programs to publish: --files needs a folder with them")
        title = f"Syrinx {version}"

        def page_notes(base: str) -> str:
            return f"{link_files(notes, base)}\n\n{checksums(files)}"

        print("Gitea:", publish(f"{gitea_url}/api/v1/repos/{gitea_repo}", env("GITEA_TOKEN", ""), tag, title,
                                page_notes(f"{gitea_url}/{gitea_repo}/src/tag/{tag}"), files), flush=True)
        if not hub_repo:
            print("GitHub: skipped (the RELEASE_GITHUB_REPO variable isn't set)")
            return 0
        if not hub_token:
            raise ReleaseError("the Gitea page is there, but for GitHub the RELEASE_GITHUB_TOKEN secret is missing")
        api = f"{hub_api}/repos/{hub_repo}"
        wait_for_tag(api, hub_token, tag, git(args.repo_dir, "rev-parse", f"refs/tags/{tag}").strip(), args.wait)
        # legacy: GitHub picks Latest by version and date, so a 0.1.1 after 0.2.0 doesn't take it.
        print("GitHub:", publish(api, hub_token, tag, title, page_notes(f"https://github.com/{hub_repo}/blob/{tag}"),
                                 files, f"{hub_uploads}/repos/{hub_repo}", {"make_latest": "legacy"}))
    except ReleaseError as e:
        print(f"RELEASE FAILED: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
