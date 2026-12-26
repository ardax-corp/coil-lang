#!/usr/bin/env python3
"""Publish one platform's files into a GitHub release.

    scripts/publish_release.py --tag edge --triple T --commit SHA DIST

.github/workflows/platform.yml runs this for each platform as soon as it is
built, so several can publish into one release at the same moment, in any
order, and some may never come. Hence:

- Only this platform's assets (those with its triple in their name, and the
  kits it packs for others, KITS_FOR) are replaced or removed. Each one's label names the commit it was built from.
- SHA256SUMS (and, for `edge`, the notes and the tag) belong to all of them.
  They are always written from what the release holds, then read back and
  written again until they agree with it: whoever writes last sees every
  asset, so no platform can leave them without another's files.
- An older commit does not replace a newer one's files.

Needs `gh` with GH_TOKEN and GH_REPO, and for `edge` a checkout to push the tag
from.
"""

import argparse
import hashlib
import json
import random
import re
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile
from pathlib import Path

SUMS = "SHA256SUMS"
LABEL = re.compile(r"\(([0-9a-f]{40})\)$")
PLATFORMS = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "wasm32-wasip1",
]
# Link kits of targets no runner builds on, packed by another platform's job.
KITS_FOR = {
    "x86_64-unknown-linux-gnu": ["aarch64-linux-android", "x86_64-linux-android"],
    "wasm32-wasip1": ["wasm32-unknown-emscripten", "wasm32-wasip1-threads"],
}
NOTES = """\
Rolling pre-release of coil, rebuilt from main after every green CI run. Each platform is replaced as soon as its build is done, so they can be from different commits:

{table}

Not a stable release: the binaries and this tag are replaced on every build. A toolkit and a link kit work together only when they are from the same commit.
`coil-<triple>.tar.gz` (on Windows also as `.zip`) holds the whole toolkit (coil, coil-test, coil-fmt, coil-doc, coil-lsp, coil-debug, coil-dissect, coil-embed, and libcoil.a, the runtime `coil package --runtime rust` links native executables with, which coil also carries inside it, and `targets/lld/lld`, the linker `coil package --target` runs) under one directory; `coil-target-<triple>.tar.gz` is the kit for building that target from any host (`spool target add <triple>`, or unpack it into `targets/` beside coil; the wasm32-wasip1 one holds the runner coil-embed.wasm and what a program that calls C links it again from, the wasm32-unknown-emscripten one (for the browser) and the wasm32-wasip1-threads one (WASI hosts with wasi-threads) come with the wasm32-wasip1 build, and the Android ones with the x86_64-unknown-linux-gnu build); `coil-embed-<triple>` is the standalone packaging runner. `coil-wasm32-wasip1.wasm` is coil for WASI (the website playground). `coil-embed-wasm32-wasip1.wasm` is the runner `coil package --target wasm32-wasip1` uses (the same file as in its kit). `SHA256SUMS` lists their checksums."""


class GitHub:
    """The release operations, through `gh`."""

    def __init__(self, tag):
        self.tag = tag

    def gh(self, *args, check=True):
        r = subprocess.run(["gh", *args], capture_output=True, encoding="utf-8")
        if check and r.returncode:
            raise RuntimeError(f"gh {' '.join(args[:4])}: {r.stderr.strip()}")
        return r

    def release(self):
        """The release, or None when there is none yet."""
        r = self.gh("api", f"repos/{{owner}}/{{repo}}/releases/tags/{self.tag}", check=False)
        if r.returncode == 0:
            return json.loads(r.stdout)
        if "HTTP 404" in r.stderr:
            return None
        raise RuntimeError(r.stderr.strip())

    def assets(self):
        release = self.release()
        assets, page = [], 1
        while True:
            path = f"repos/{{owner}}/{{repo}}/releases/{release['id']}/assets?per_page=100&page={page}"
            got = json.loads(self.gh("api", path).stdout)
            assets += got
            if len(got) < 100:
                return assets
            page += 1

    def create(self, prerelease):
        kind = ["--prerelease"] if prerelease else ["--generate-notes"]
        self.gh("release", "create", self.tag, "--verify-tag", "--title", self.tag, *kind,
                *(["--notes", ""] if prerelease else []))

    def upload(self, path, label=None):
        self.gh("release", "upload", self.tag, f"{path}#{label}" if label else str(path), "--clobber")

    def delete(self, asset):
        self.gh("api", "-X", "DELETE", f"repos/{{owner}}/{{repo}}/releases/assets/{asset['id']}")

    def notes(self, text):
        self.gh("release", "edit", self.tag, "--prerelease", "--title", self.tag, "--notes", text)

    def compare(self, base, head):
        """head against base: ahead, behind, identical or diverged."""
        r = self.gh("api", f"repos/{{owner}}/{{repo}}/compare/{base}...{head}?per_page=1", check=False)
        return json.loads(r.stdout)["status"] if r.returncode == 0 else "diverged"

    def tag_commit(self):
        r = self.gh("api", f"repos/{{owner}}/{{repo}}/commits/{self.tag}", check=False)
        return json.loads(r.stdout)["sha"] if r.returncode == 0 else None

    def move_tag(self, commit):
        # The checkout holds no credentials: `gh` answers for GH_TOKEN.
        auth = ["-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential"]
        subprocess.run(["git", *auth, "push", "-f", "origin", f"{commit}:refs/tags/{self.tag}"], check=True)


def attempt(what, act, tries=6, wait=5):
    """`act()`, again when GitHub or another platform's publish got in the way."""
    for n in range(tries):
        try:
            return act()
        except (RuntimeError, subprocess.CalledProcessError) as e:
            if n == tries - 1:
                raise
            print(f"{what}: {e}; again in {wait * (n + 1)} s", flush=True)
            time.sleep(wait * (n + 1))


def names_in(archive):
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            return z.namelist()
    with tarfile.open(archive) as t:
        return t.getnames()


def ships(triple, name):
    """Whether the asset `name` is this platform's."""
    return triple in name or name in [f"coil-target-{t}.tar.gz" for t in KITS_FOR.get(triple, [])]


def missing(dist, triple):
    """What this platform must ship and does not."""
    problems = []
    for target in KITS_FOR.get(triple, []) + ([] if triple.endswith("-linux-gnu") else [triple]):
        kit = dist / f"coil-target-{target}.tar.gz"
        if not kit.is_file():
            problems.append(f"no {kit.name}")
        elif f"{target}/kit.toml" not in names_in(kit):
            problems.append(f"{kit.name} has no {target}/kit.toml")
    if triple == "wasm32-wasip1":
        return problems + [f"no {n}" for n in (f"coil-{triple}.wasm", f"coil-embed-{triple}.wasm") if not (dist / n).is_file()]
    windows = "-windows-" in triple
    # The runtime beside coil (without it spool packages the slower JIT
    # runner) and lld for `coil package --target`.
    want = [f"coil-{triple}/{n}" for n in ("libcoil.a", "targets/lld/lld" + (".exe" if windows else ""))]
    for ext in [".tar.gz", ".zip"] if windows else [".tar.gz"]:
        archive = dist / f"coil-{triple}{ext}"
        if not archive.is_file():
            problems.append(f"no {archive.name}")
            continue
        have = set(names_in(archive))
        problems += [f"{archive.name} has no {w}" for w in want if w not in have]
    if not (dist / f"coil-embed-{triple}{'.exe' if windows else ''}").is_file():
        problems.append(f"no coil-embed-{triple}")
    return problems


def label_commit(asset):
    m = LABEL.search(asset.get("label") or "")
    return m and m.group(1)


def uploaded(assets):
    return [a for a in assets if a["state"] == "uploaded" and a.get("digest")]


def sums_text(assets):
    lines = [
        f"{a['digest'].removeprefix('sha256:')}  {a['name']}\n"
        for a in sorted(uploaded(assets), key=lambda a: a["name"])
        if a["name"] != SUMS
    ]
    return "".join(lines)


def notes_text(assets):
    rows = ["| platform | commit | published (UTC) |", "|---|---|---|"]
    for p in PLATFORMS:
        mine = [a for a in uploaded(assets) if p in a["name"]]
        if not mine:
            continue
        newest = max(mine, key=lambda a: a["created_at"])
        commit = label_commit(newest)
        rows.append(f"| {p} | {commit or 'an earlier build'} | {newest['created_at'][:16].replace('T', ' ')} |")
    return NOTES.format(table="\n".join(rows))


def settle(hub, edge, commit, tries=30):
    """Make what all platforms share agree with the assets the release holds."""
    failed = None
    for _ in range(tries):
        try:
            if settled(hub, edge, commit):
                return
            failed = None
        except (RuntimeError, subprocess.CalledProcessError) as e:
            failed = e
            print(f"another platform may be publishing: {e}; again", flush=True)
        # Another platform may have written what it saw before our assets
        # were there: look again, not in step with it.
        time.sleep(random.uniform(2, 10))
    raise SystemExit(f"error: SHA256SUMS or the notes do not settle ({failed or 'they keep changing'}); re-run this job")


def settled(hub, edge, commit):
    """Whether everything agrees already; writes what does not."""
    assets = hub.assets()
    right = True
    text = sums_text(assets)
    want = "sha256:" + hashlib.sha256(text.encode()).hexdigest()
    if not any(a["name"] == SUMS and a.get("digest") == want for a in assets):
        right = False
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / SUMS
            path.write_text(text, newline="\n")
            hub.upload(path)
    if edge:
        notes = notes_text(assets)
        if (hub.release()["body"] or "").replace("\r\n", "\n").strip() != notes.strip():
            right = False
            hub.notes(notes)
        now = hub.tag_commit()
        if now != commit and (now is None or hub.compare(now, commit) != "behind"):
            right = False
            hub.move_tag(commit)
    return right


def publish(hub, dist, triple, commit, edge):
    problems = missing(dist, triple)
    if problems:
        raise SystemExit("error: " + "; ".join(problems))
    files = sorted(p for p in dist.iterdir() if p.is_file())
    stray = [p.name for p in files if not ships(triple, p.name)]
    if stray:
        raise SystemExit(f"error: not {triple} files: {', '.join(stray)}")

    if hub.release() is None:
        if edge and hub.tag_commit() is None:
            hub.move_tag(commit)
        try:
            hub.create(prerelease=edge)
        except RuntimeError:
            # Another platform was first.
            if attempt("release", hub.release) is None:
                raise

    before = [a for a in hub.assets() if ships(triple, a["name"])]
    for other in {label_commit(a) for a in before} - {None, commit}:
        if hub.compare(other, commit) == "behind":
            print(f"::notice::{triple} is already published from {other}, which is newer than {commit}")
            return False

    for p in files:
        attempt(p.name, lambda: hub.upload(p, f"{p.name} ({commit})"))
        print(f"published {p.name}", flush=True)
    names = {p.name for p in files}
    for a in before:
        # What this platform no longer ships.
        if a["name"] not in names:
            hub.delete(a)
    settle(hub, edge, commit)
    return True


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--tag", required=True)
    ap.add_argument("--triple", required=True, choices=PLATFORMS)
    ap.add_argument("--commit", required=True)
    ap.add_argument("dist", type=Path)
    a = ap.parse_args()
    publish(GitHub(a.tag), a.dist, a.triple, a.commit, edge=a.tag == "edge")


if __name__ == "__main__":
    sys.exit(main())
