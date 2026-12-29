"""A job's snapshot as a difference from one the MacBook already has (citrus#247).

Home packs a whole snapshot once (`whole`) and offers it as `base`; every job after it carries only what the
base lacks (`difference`), stored as deltas against the base's files. native.sh puts them together: the base, then
the difference with `index-pack --fix-thin`. A difference is worthless without its base, so an offer names both.

Only trees, files and named extra objects go in. An annotated tag belongs to one job (native.sh acts on every tag it
finds), so the base must never carry one.
"""
import subprocess


def git(repo, *args, env=None, **kw):
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, env=env, **kw).stdout


def listed(repo, commit, extra=(), env=None):
    """Every object of the snapshot: {id: path}; files of `extra` have no path."""
    out = {commit: ""}
    for line in git(repo, "rev-list", "--objects", commit + "^{tree}", env=env).decode("utf-8", "surrogateescape").splitlines():
        oid, _, path = line.partition(" ")
        out[oid] = path
    return out | {oid: "" for oid in extra}


def pack(repo, lines, env=None):
    data = "".join(line + "\n" for line in lines).encode("utf-8", "surrogateescape")
    return git(repo, "pack-objects", "-q", "--stdout", "--threads=2", "--delta-base-offset", env=env, input=data)


def whole(repo, commit, extra=(), env=None):
    objects = listed(repo, commit, extra, env)
    kinds = git(repo, "cat-file", "--batch-check=%(objecttype)", env=env, input="\n".join(objects).encode()).split()
    if b"tag" in kinds:
        raise ValueError("a tag belongs to one job, not to the shared snapshot")
    return pack(repo, (f"{oid} {path}" for oid, path in objects.items()), env=env)


def difference(repo, commit, base, extra=(), base_extra=(), env=None):
    """`commit` without what `base` holds. The line with a minus lets git store a changed file as a delta against
    the base's version of the same path without putting that version into the pack."""
    have, want = listed(repo, base, base_extra, env), listed(repo, commit, extra, env)
    return pack(repo, [f"-{base}", *(f"{oid} {path}" for oid, path in want.items() if oid not in have)], env=env)
