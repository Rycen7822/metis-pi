"""Export immutable regular Git blobs; never checkout a symlink, submodule, or a working-tree change."""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys

from workspace import DATA, PROJECT

ZG = PROJECT / "references/zvec-grep/benchmarks/zg-retrieval"


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def has_commit(repo, revision):
    if not repo.is_dir():
        return False
    cmd = ["git", "--git-dir", str(repo), "cat-file", "-e", revision + "^{commit}"]
    return subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0


def git_store(task, fetch):
    desc = task["corpus"]
    rev, url = desc["revision"], desc["url"]
    if not re.fullmatch(r"[0-9a-f]{40}", rev) or not url.startswith("https://github.com/"):
        raise ValueError(f"unsupported Git revision or remote: {rev} {url}")
    slug = url.rsplit("/", 1)[-1].removesuffix(".git")
    store = DATA / "git-objects" / hashlib.sha256(url.encode()).hexdigest()
    if has_commit(store, rev):
        return store
    if not fetch:
        raise ValueError(f"no local Git object for {slug}@{rev}; prepare with --fetch")
    store.parent.mkdir(parents=True, exist_ok=True)
    if not store.exists():
        run("git", "init", "--bare", "--quiet", "--template=", str(store))
    run("git", "-C", str(store), "fetch", "--quiet", "--depth=1", "--no-tags", url, rev,
        env=dict(os.environ, GIT_TERMINAL_PROMPT="0"), timeout=240)
    return store


def export(task, dest, fetch):
    repo = git_store(task, fetch)
    desc = task["corpus"]
    subdir = desc["subdir"]
    prefix = desc["revision"] + (":" + subdir if subdir not in ("", ".") else "")
    table = run("git", "-C", repo, "ls-tree", "-rlz", prefix, stdout=subprocess.PIPE).stdout
    ext, limit = None, None
    if task["suite"] == "sweqa":
        selection = json.loads((ZG / "configs/protocol.json").read_text())["index_selection"]
        ext, limit = set(selection["code_extensions"]), selection["max_file_size_bytes"]
    if task["suite"] == "quarry":
        ext, limit = {"." + task["extension"].lstrip(".")}, 1000000
    dest.mkdir()
    with subprocess.Popen(["git", "-C", repo, "cat-file", "--batch"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as blobs:
        try:
            for entry in table.split(b"\0"):
                if not entry:
                    continue
                meta, name = entry.split(b"\t", 1)
                mode, _, sha, size = meta.split()
                path = PurePosixPath(os.fsdecode(name))
                if mode not in (b"100644", b"100755"):
                    continue
                if path.is_absolute() or ".." in path.parts or ".git" in path.parts:
                    raise ValueError(f"unsafe source path: {path}")
                if ext is not None and (path.suffix.lower() not in ext or int(size) > limit):
                    continue
                full = dest / path
                full.parent.mkdir(parents=True, exist_ok=True)
                blobs.stdin.write(sha + b"\n")
                blobs.stdin.flush()
                if blobs.stdout.readline().split() != [sha, b"blob", size]:
                    raise ValueError(f"invalid Git object for {path}")
                remaining = int(size)
                with full.open("xb") as out:
                    while remaining:
                        block = blobs.stdout.read(min(remaining, 1024 * 1024))
                        if not block:
                            raise EOFError(str(path))
                        out.write(block)
                        remaining -= len(block)
                if blobs.stdout.read(1) != b"\n":
                    raise ValueError("invalid git cat-file record")
                if mode == b"100755":
                    full.chmod(0o755)
        finally:
            blobs.stdin.close()
        if blobs.wait() != 0:
            raise RuntimeError("git cat-file failed")


def fingerprint(root):
    if root.is_symlink() or not root.is_dir():
        raise ValueError(f"not a physical source directory: {root}")
    digest, count = hashlib.sha256(), 0
    for here, dirs, files in os.walk(root):
        dirs.sort()
        if any((Path(here) / d).is_symlink() for d in dirs):
            raise ValueError("linked directory in corpus")
        for name in sorted(files):
            path = Path(here) / name
            if path.is_symlink() or not path.is_file():
                raise ValueError(f"not a regular file: {path}")
            with path.open("rb") as f:
                hashed = hashlib.file_digest(f, "sha256").digest()
            digest.update(os.fsencode(path.relative_to(root)) + b"\0" + hashed)
            count += 1
    if not count:
        raise ValueError(f"empty corpus: {root}")
    return {"sha256": digest.hexdigest(), "files": count}


if __name__ == "__main__":
    op, directory = sys.argv[1:]
    if op == "export":
        body = json.load(sys.stdin)
        export(body, Path(directory), body["fetch"])
    elif op == "repoqa-cosqa":
        from repoqa_cosqa_data import materialize
        body = json.load(sys.stdin)
        materialize(body, Path(directory), body["fetch"])
    elif op == "hash":
        print(json.dumps(fingerprint(Path(directory))))
    else:
        raise ValueError(op)
