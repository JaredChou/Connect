"""Assemble and check the standard ZIP containing signed update material.

Run after the official signer and both installation packages are ready.
This script has no access to a signing key. Clients verify each signature.
"""
import argparse
import gzip
import hashlib
import json
import lzma
from pathlib import Path
import zipfile

NAME = "Connect-Update.zip"
INSTALLERS = ("Connect-Windows-x64.zip", "Connect-Linux-x86_64.tar.gz")
FIRST = ("index.json", "Connect.xz", "connect-node.gz")
EXTRA = ("Connect.json", "Connect.xz.json", "connect-node.json", "connectctl.json",
         "ffmpeg-9.1.tar.xz")
NOTICES = ("LICENSES.txt", "RUST-COPYRIGHT.html", "THIRD-PARTY.md")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def sha256(body):
    return hashlib.sha256(body).hexdigest()


def add(archive, name, data, stored):
    info = zipfile.ZipInfo(name)
    info.create_system = 0
    info.external_attr = 32
    archive.writestr(info, data, zipfile.ZIP_STORED if stored else zipfile.ZIP_DEFLATED)


def package(directory, notices):
    output = directory / NAME
    payload = {}
    for name in FIRST + EXTRA + INSTALLERS:
        path = directory / name
        require(path.is_file() and not path.is_symlink(), name)
        payload[name] = path.read_bytes()
    index = json.loads(payload["index.json"])
    require(len(payload["index.json"]) == 4096, "incorrect index size")
    for target, file in [("windows", "Connect.json"), ("xz", "Connect.xz.json"),
                         ("node", "connect-node.json")]:
        require(index[target] == json.loads(payload[file]), "manifest mismatch")
    for target, data in [("xz", payload["Connect.xz"]), ("gzip", payload["connect-node.gz"]),
                         ("windows", lzma.decompress(payload["Connect.xz"])),
                         ("node", gzip.decompress(payload["connect-node.gz"]))]:
        auth = index[target]["update"]
        require(len(data) == auth["len"] and sha256(data) == auth["sha256"], target)
    require(sha256(payload["ffmpeg-9.1.tar.xz"]) ==
            "1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433",
            "incorrect FFmpeg source")
    sums = "".join(f"{sha256(payload[n])}  {n}\n" for n in INSTALLERS + FIRST + EXTRA)
    with zipfile.ZipFile(output, "x") as z:
        for name in FIRST + EXTRA:
            add(z, name, payload[name], True)
        add(z, "SHA256SUMS", sums.encode("ascii"), False)
        add(z, "LICENSE", (Path(__file__).resolve().parents[1] / "LICENSE").read_bytes(), False)
        for name in NOTICES:
            add(z, "notices/" + name, (notices / name).read_bytes(), False)
    with zipfile.ZipFile(output) as z:
        require(z.testzip() is None, "ZIP checksum")
        raw = output.read_bytes()
        position = 0
        for name in FIRST:
            entry = z.getinfo(name)
            require(entry.header_offset == position and not entry.extra and not entry.flag_bits
                    and entry.compress_type == zipfile.ZIP_STORED, "incorrect member layout")
            position += 30 + len(name)
            end = position + len(payload[name])
            require(raw[position:end] == payload[name], "incorrect range")
            position = end
        require(len(raw) <= 144 * 1024 * 1024, "release too large")
    print(NAME, len(raw), sha256(raw))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--notices", type=Path, default=Path("build/notices"))
    args = parser.parse_args()
    package(args.directory, args.notices)
