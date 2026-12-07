"""Read and write the Apple Silicon engine release archive."""

import gzip
import hashlib
import io
import json
import os
import platform
import re
import shutil
import sys
import tarfile
from pathlib import Path
from tempfile import TemporaryDirectory


TARGET = "aarch64-apple-darwin"
DIRECTORIES = ("board-assets", "skills", "skills/nucleus")
FILES = (
    "nucleus", "nucleus.sha256", "board-assets/app.js", "board-assets/index.html",
    "skills/nucleus/SKILL.md", "skills/nucleus/batch.md",
    "skills/nucleus/operator-admin.md", "release.json",
)
MEMBERS = (*DIRECTORIES, *FILES)
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[\w.-]+)?(?:\+[\w.-]+)?", re.ASCII)
COMMIT = re.compile(r"[0-9a-f]{40}")


def archive_name(version):
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise ValueError("Invalid engine release version.")
    return f"nucleus-v{version}-{TARGET}.tar.gz"


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def checksum_line(digest, name):
    return f"{digest}  {name}\n"


def verify_checksum(sidecar, name, actual):
    pattern = rb"([0-9a-f]{64})  " + re.escape(name.encode()) + rb"\n"
    match = re.fullmatch(pattern, sidecar.read_bytes())
    if not match:
        raise ValueError(f"Malformed SHA-256 sidecar for {name}.")
    if match[1].decode() != actual:
        raise ValueError(f"SHA-256 mismatch for {name}.")


def pack(source, output, version, revision):
    name = archive_name(version)
    if not COMMIT.fullmatch(revision):
        raise ValueError("Invalid engine source commit.")
    (source / "nucleus.sha256").write_text(checksum_line(sha256(source / "nucleus"), "nucleus"))
    metadata = {"version": version, "sourceCommit": revision, "platform": TARGET}
    (source / "release.json").write_text(json.dumps(metadata) + "\n")
    with TemporaryDirectory(prefix=".engine-package-", dir=output) as workspace:
        archive = Path(workspace) / name
        with tarfile.open(archive, "x:gz", format=tarfile.USTAR_FORMAT) as bundle:
            for member in MEMBERS:
                bundle.add(source / member, arcname=member, recursive=False)
        sidecar = archive.with_suffix(".gz.sha256")
        sidecar.write_text(checksum_line(sha256(archive), name))
        # Each output appears complete and an existing package is never replaced.
        os.link(archive, output / name)
        try:
            os.link(sidecar, output / sidecar.name)
        except OSError:
            (output / name).unlink()
            raise
    print(output / name)


def unpack(archive, destination):
    # Verify the exact bytes passed to the decoder, even if the source file changes.
    data = archive.read_bytes()
    verify_checksum(archive.with_suffix(".gz.sha256"), archive.name, hashlib.sha256(data).hexdigest())
    seen = set()
    with gzip.GzipFile(fileobj=io.BytesIO(data)) as stream, tarfile.open(fileobj=stream, mode="r:") as bundle:
        for member in bundle:
            if member.name not in MEMBERS or member.name in seen:
                raise ValueError(f"Unexpected or duplicate archive path {member.name!r}.")
            seen.add(member.name)
            target = destination / member.name
            if member.name in DIRECTORIES and member.isdir() and member.size == 0:
                target.mkdir(parents=True, exist_ok=True, mode=0o700)
            elif (member.name in FILES and member.type in (tarfile.REGTYPE, tarfile.AREGTYPE)
                  and member.size > 0 and member.sparse is None):
                target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                with bundle.extractfile(member) as payload, target.open("xb") as output:
                    shutil.copyfileobj(payload, output)
                target.chmod(0o700 if member.name == "nucleus" else 0o600)
            else:
                raise ValueError(f"Unexpected archive member type or size for {member.name!r}.")
        if seen != set(MEMBERS):
            raise ValueError("Incomplete engine release archive.")
        # tarfile accepts EOF after the last member. Require the two end blocks
        # and read to gzip EOF so a truncated trailer also fails.
        stream.seek(bundle.offset)
        if stream.read(1024) != bytes(1024):
            raise ValueError("Missing end blocks in engine release archive.")
        if any(block.strip(b"\0") for block in iter(lambda: stream.read(65536), b"")):
            raise ValueError("Unexpected data after the engine release archive.")

    metadata = json.loads((destination / "release.json").read_text())
    if not isinstance(metadata, dict) or metadata.get("platform") != TARGET:
        raise ValueError(f"Expected an engine release for {TARGET}.")
    revision = metadata.get("sourceCommit")
    if not isinstance(revision, str) or not COMMIT.fullmatch(revision):
        raise ValueError("Invalid engine source commit.")
    if archive_name(metadata.get("version")) != archive.name:
        raise ValueError("Engine release name does not match its metadata.")
    verify_checksum(destination / "nucleus.sha256", "nucleus", sha256(destination / "nucleus"))
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise ValueError(f"Installing an engine release requires a native {TARGET} host.")
    print(revision)


if __name__ == "__main__":
    try:
        mode, *args = sys.argv[1:]
        if mode == "pack" and len(args) == 4:
            pack(Path(args[0]), Path(args[1]), *args[2:])
        elif mode == "unpack" and len(args) == 2:
            unpack(*map(Path, args))
        else:
            raise ValueError("Expected pack SOURCE OUTPUT VERSION COMMIT or unpack ARCHIVE DESTINATION.")
    except (OSError, ValueError, EOFError, tarfile.TarError) as error:
        sys.exit(str(error))
