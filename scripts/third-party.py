"""Build the release notice bundle from the locked packages, without networking."""
from __future__ import annotations

import argparse
from collections import defaultdict
from hashlib import sha256
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
TARGETS = {
    "Windows": ("connect-client", "x86_64-pc-windows-msvc"),
    "Linux": ("connect-node", "x86_64-unknown-linux-musl"),
}
DOC = re.compile(
    r"(?:licen[cs]es?|copying|notices?|authors|copyright|unlicense|patents)(?:[-_.].*)?",
    re.I,
)
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
MUSL_SHA = "f9bc4423732350eb0b3f7ed7e91d530298476f8fec0c6c427a1c04ade22655af"
AMD64_SHA = "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce"
WINTUN_NOTICE_SHA = "183adac21e7d96c508c8fd34d394b7b6708bc81564ad1bad61ab66143a008cd2"
MEDIA = {
    "ffmpeg.tar.xz": "ffmpeg-9.1",
    "intel.tar.gz": "libvpl-2.17.0",
    "amf.tar.gz": "amf-headers-v1.5.3",
    "nv.tar.gz": "nv-codec-headers-n12.2.72.0",
}


def run(*args: str) -> str:
    return subprocess.check_output(args, cwd=ROOT, encoding="utf-8").strip()


def check(ok: bool, message: str):
    if not ok:
        raise ValueError(message)


def verify(path: Path, digest: str):
    check(sha256(path.read_bytes()).hexdigest() == digest.lower(),
          f"Unrecognized or damaged input: {path.name}")


def clean(text: str) -> str:
    # Retain the upstream authors' notices, but never the build machine's paths.
    check(bool(text.strip()) and not re.search(
        r"(?i)\x00|(?:file:///|[A-Z]:[\\/](?:Users|Documents)|/home/[^/]+/|/Users/[^/]+/)"
        r"|-----BEGIN [A-Z ]*PRIVATE KEY-----", text), "Unsafe or empty release notice")
    check(not any(s.as_posix().lower() in text.replace('\\', '/').lower()
                  for s in (ROOT, Path.home()) if len(s.parts) > 1), "Local path in notice")
    return text.lstrip("\ufeff").replace("\r\n", "\n")


def read(path: Path) -> str:
    return clean(path.read_text("utf-8-sig"))


def dependency_graph():
    lock = tomllib.loads(read(ROOT / "Cargo.lock"))
    checksums = {(p["name"], p["version"]): p["checksum"]
                 for p in lock["package"] if p.get("source") == CRATES_IO}
    packages = {}
    targets = defaultdict(set)
    for system, (package, triple) in TARGETS.items():
        # Metadata locates locked archives; tree supplies the actual feature-selected
        # normal + build graph for a single package. Never publish a metadata dump.
        meta = json.loads(run("cargo", "metadata", "--locked", "--offline",
                              "--format-version", "1", "--filter-platform", triple))
        by_key = {(p["name"], p["version"]): p for p in meta["packages"]}
        tree = run("cargo", "tree", "--locked", "--offline", "-p", package, "--target",
                   triple, "-e", "normal,build", "--prefix", "none", "--format", "{p}")
        for line in tree.splitlines():
            m = re.match(r"^([\w-]+) v(\S+)", line)
            check(m is not None, "Unexpected Cargo output")
            key = m.groups()
            entry = by_key[key]
            if entry["id"] in meta["workspace_members"]:
                continue
            check(entry["source"] == CRATES_IO and key in checksums and entry["license"],
                  f"Review source and license of {key[0]}")
            packages[key] = entry
            targets[key].add(system)
    return packages, targets, checksums


def archive_text(archive, member):
    check(member.isfile() and member.size <= 2**21, f"Invalid notice: {member.name}")
    return clean(archive.extractfile(member).read().decode("utf-8-sig"))


# Some native and ISC source files carry their own notices in addition to
# the package-level license. Read only leading comment blocks, never code.
HEADER_CRATES = {"ring", "rustls-webpki", "opusic-sys", "openh264-sys2", "sdl3-src"}
PERMISSION = re.compile(
    r"redistribution and use|permission is hereby|permission to use|permission is granted"
    r"|permitted provided|provided .as.is.|permission to copy", re.I
)


def source_notice(data):
    text = data.decode("utf-8-sig", "replace").replace("\r\n", "\n").lstrip()
    blocks = []
    while text.startswith(("/*", "//", ";")):
        m = re.match(r"(?s)^/\*.*?\*/|^(?://[^\n]*\n)+|^(?:;[^\n]*\n)+", text)
        if not m:
            break
        blocks.append(m[0])
        head = "\n".join(blocks)
        if "copyright" in head.lower() and PERMISSION.search(head):
            # OpenH264 appends per-file Doxygen documentation to the notice.
            return re.sub(r"(?ms)^\s*\*\s*\\file\b.*", "\n */", head).strip()
        text = text[m.end():].lstrip()
    return None


def rust_notices(entry, digest):
    folder = Path(entry["manifest_path"]).parent
    name = f'{entry["name"]}-{entry["version"]}'
    archive_path = folder.parents[2] / "cache" / folder.parent.name / f"{name}.crate"
    verify(archive_path, digest)
    notices = {}
    headers = {}
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive:
            path = PurePosixPath(member.name).relative_to(name).as_posix()
            if not member.isfile():
                continue
            if not DOC.fullmatch(PurePosixPath(path).name):
                if (entry["name"] in HEADER_CRATES
                        and PurePosixPath(path).suffix.lower() in
                        {".rs", ".c", ".cpp", ".h", ".asm", ".s", ".inc"}):
                    notice = source_notice(archive.extractfile(member).read(8192))
                    if notice:
                        headers.setdefault(notice, path)
                continue
            # HIDAPI is offered under a choice of terms. Use the BSD option.
            if path in {"SDL/src/hidapi/LICENSE-gpl3.txt", "SDL/src/hidapi/LICENSE-orig.txt"}:
                continue
            notices[path] = archive_text(archive, member)
    for text, example in headers.items():
        notices["Source notice, e.g. " + example] = text
    return notices


def rust_packages(collect, docs):
    packages, targets, checksums = dependency_graph()
    license_files = {k: rust_notices(p, checksums[k]) for k, p in packages.items()}
    bsd = license_files["openh264-sys2", "0.9.10"]["upstream/LICENSE"]
    check(bsd.startswith("Copyright (c) 2013, Cisco Systems"), "Recheck OpenH264")
    # openh264-rs README attributes its Rust wrappers to Ralf Biedert under
    # BSD-2-Clause. Use the same 2-clause form and keep Cisco's original too.
    wrapper = "Copyright (c) Ralf Biedert\n" + bsd.split("\n", 1)[1]
    # Some rustls-cert-utils crates predate the monorepo's MIT license file.
    # Verify the standard text against the upstream notice (ignoring whitespace).
    mit = read(docs / "licenses/MIT.txt").replace("<year> <copyright holders>", "2023 MOZGIII")
    check(sha256(" ".join(mit.split()).encode()).hexdigest() ==
          "fcd9989873bbd4565fd01fdb9fbc5c255f166401861a7aa8eafb99688e526da2",
          "Review MOZGIII/rustls-cert-utils/LICENSE")
    apache = read(docs / "licenses/Apache-2.0.txt")
    for key, entry in sorted(packages.items()):
        name, version = key
        spdx = entry["license"]
        texts = license_files[key]
        if name in {"openh264", "openh264-sys2"}:
            texts["Rust wrapper / README, BSD-2-Clause"] = wrapper
        if not texts and entry["repository"] == "https://github.com/MOZGIII/rustls-cert-utils":
            check(spdx == "MIT", "Review rustls-cert-utils")
            texts["MOZGIII/rustls-cert-utils / MIT"] = mit
        if not texts or set(texts) == {"LICENSE-BSD3"}:
            # iroh also carries BSD notices for code derived from Tailscale.
            check(spdx in ("MIT OR Apache-2.0", "MIT/Apache-2.0"),
                  f"Missing notice for {name} {version}")
            texts["Apache-2.0 option"] = apache
        if name == "sdl3-src":
            check({"SDL/LICENSE.txt", "SDL/src/hidapi/LICENSE-bsd.txt"} <= texts.keys(),
                  "Review the bundled SDL/HIDAPI licenses")
        label = f"{name} {version}  |  {spdx}  |  {', '.join(sorted(targets[key]))}"
        for path, text in sorted(texts.items()):
            collect(label, path, text)
    return len(packages)


def media_notices(collect):
    config = read(ROOT / "build/static-media/ff/config.h")
    for item in ["CONFIG_GPL", "CONFIG_NONFREE", "CONFIG_VERSION3"]:
        check(f"#define {item} 0\n" in config, f"Review FFmpeg {item}")
    check('#define FFMPEG_LICENSE "LGPL version 2.1 or later"' in config,
          "Review FFmpeg license")
    script = read(ROOT / "scripts/build-media.ps1")
    hashes = dict(re.findall(r"Install-ConnectMediaSource '([^']+)' '[^']+' '([a-fA-F0-9]{64})'", script))
    ff_extra = {"libavcodec/faandct.c", "libavcodec/jfdctfst.c", "libavcodec/jrevdct.c",
                "libavutil/adler32.c", "libavutil/avsscanf.c", "libavutil/fixed_dsp.c",
                "libavutil/fixed_dsp.h", "libavutil/softfloat_tables.h", "libavutil/uuid.c"}
    for archive_name, root in MEDIA.items():
        archive_path = ROOT / "build/media" / archive_name
        verify(archive_path, hashes[archive_name])
        headers = archive_name in ("amf.tar.gz", "nv.tar.gz")
        required = ({"LICENSE.md", "COPYING.LGPLv2.1"} | ff_extra if archive_name == "ffmpeg.tar.xz"
                    else {"LICENSE", "third-party-programs.txt"} if not headers else set())
        found = set()
        with tarfile.open(archive_path, "r|*") as archive:
            for member in archive:
                if not member.isfile():
                    continue
                path = PurePosixPath(member.name).relative_to(root).as_posix()
                if path not in required and not (headers and path.endswith(".h")):
                    continue
                raw = archive_text(archive, member)
                if headers:
                    first = re.match(r"(?s)^/\*.*?\*/|^(?://[^\n]*\n)+", raw)
                    check(first is not None and "permission" in first[0].lower(),
                          f"Review vendor header {path}")
                    raw = first[0]
                elif path in ff_extra:
                    comments = re.findall(r"/\*.*?\*/", raw[:9000], re.S)
                    raw = "\n".join(c for c in comments if "copyright" in c.lower())
                collect(root + "  |  Windows", path, raw)
                found.add(path)
        check(bool(found) and required <= found, f"Missing notices for {root}")
    wintun = ROOT / "build/wintun-sdk/wintun"
    verify(wintun / "LICENSE.txt", WINTUN_NOTICE_SHA)
    verify(wintun / "bin/amd64/wintun.dll", AMD64_SHA)
    collect("Wintun 0.14.1  |  Windows", "LICENSE.txt", read(wintun / "LICENSE.txt"))
    api = read(wintun / "include/wintun.h")
    check("GPL-2.0 OR MIT" in api and "2018-2021 WireGuard LLC" in api, "Check Wintun API")
    mit = Path(run("rustc", "--print", "sysroot")) / "share/doc/rust/licenses/MIT.txt"
    collect("Wintun 0.14.1  |  Windows", "wintun.h / MIT option",
            read(mit).replace("<year> <copyright holders>", "2018-2021 WireGuard LLC. All Rights Reserved."))


def generate(musl: Path):
    docs = Path(run("rustc", "--print", "sysroot")) / "share/doc/rust"
    runtime = run("rustc", "--version").split()[1]
    texts = {}
    entries = defaultdict(set)

    def add(label, file, text):
        body = clean(text).rstrip("\n") + "\n"
        tag = sha256(body.encode()).hexdigest()[:16]
        check(texts.setdefault(tag, body) == body, "License identifier collision")
        entries[label].add(f"{file}  [{tag}]")

    count = rust_packages(add, docs)
    media_notices(add)
    verify(musl, MUSL_SHA)
    libdir = Path(run("rustc", "--print", "target-libdir", "--target", TARGETS["Linux"][1]))
    check(b"1.2.5\0" in (libdir / "self-contained/libc.a").read_bytes(),
          "Review the musl runtime version")
    add("musl 1.2.5  |  Linux", "COPYRIGHT", read(musl))
    for name in ("MIT", "Apache-2.0", "LLVM-exception"):
        add(f"Rust {runtime}  |  Linux, Windows", name, read(docs / "licenses" / f"{name}.txt"))

    index = [
        "Connect | Third-party notices",
        "Cargo packages are identified by name and exact version at https://crates.io/crates/<name>/<version>.",
        "The inventory includes normal and build dependencies. Inclusion does not imply runtime linkage.",
        "Bracketed identifiers refer to the complete texts below. Identical texts are stored once.",
        "See THIRD-PARTY.md for native dependencies and RUST-COPYRIGHT.html for Rust library notices.",
        "",
    ]
    for label, files in sorted(entries.items(), key=lambda item: item[0].lower()):
        index.extend((label, *("  " + file for file in sorted(files)), ""))
    for tag, body in sorted(texts.items()):
        index.extend(("=" * 76, f"[{tag}]", "", body))
    library = read(docs / "COPYRIGHT-library.html")
    check(not re.search(r"<(?:script|iframe|img|object)\b", library, re.I), "Review Rust notices")
    outputs = {
        "THIRD-PARTY.md": read(ROOT / "THIRD-PARTY.md"),
        "LICENSES.txt": clean("\n".join(index)),
        "RUST-COPYRIGHT.html": library,
    }
    out = ROOT / "build/notices"
    out.mkdir(parents=True, exist_ok=True)
    check(out.resolve() == out and all(p.name in outputs for p in out.iterdir()),
          "Unexpected files or links in build/notices")
    for filename, content in outputs.items():
        target = out / filename
        check(not target.is_symlink() and (not target.exists() or target.stat().st_nlink == 1),
              "Refusing to overwrite a linked file")
        target.write_bytes(content.encode("utf-8"))
    print(f"{count} locked registry packages, {len(texts)} unique texts, {len(outputs)} notice files")


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--musl-copyright", type=Path, required=True, help="COPYRIGHT from musl 1.2.5")
    generate(args.parse_args().musl_copyright)
