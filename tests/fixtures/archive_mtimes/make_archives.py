#!/usr/bin/env python3
"""Writes a.tar.gz and b.zip, the archives of the archive_mtimes fixture
(deterministic bytes; run from this directory)."""
import gzip
import io
import struct
import tarfile
import zipfile


def tar_bytes():
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.PAX_FORMAT) as tar:
        def add(name, mtime, data=b"", kind=tarfile.REGTYPE, mode=0o644, link="", pax=None):
            info = tarfile.TarInfo(name)
            info.type = kind
            info.mtime = mtime
            info.mode = mode
            info.linkname = link
            info.size = len(data) if kind == tarfile.REGTYPE else 0
            info.uname = info.gname = ""
            if pax:
                info.pax_headers = pax
            tar.addfile(info, io.BytesIO(data) if kind == tarfile.REGTYPE else None)

        add("t", 1600000000, kind=tarfile.DIRTYPE, mode=0o755)
        add("t/f.txt", 1600000000, b"f\n")
        add("t/x.sh", 1600000100, b"#!/bin/sh\n", mode=0o755)
        # A PAX mtime with a fraction: commons-compress keeps milliseconds.
        add("t/frac.txt", 1600000200, b"frac\n", pax={"mtime": "1600000200.25"})
        # (No hard link: bazel-rs cannot publish a repository tree with one,
        # docs/ARCHIVE_SYMLINKS.md; it shares its target's inode and times.)
        add("t/sl", 1600000400, kind=tarfile.SYMTYPE, link="f.txt")
        # A repeated entry: the later one's data and time.
        add("t/dup.txt", 1600000500, b"one\n")
        add("t/dup.txt", 1600000600, b"two\n")
        add("t/sub", 1600000700, kind=tarfile.DIRTYPE, mode=0o755)
        add("t/sub/old.txt", 0, b"old\n")
        # In the future (2096).
        add("t/future.txt", 4000000000, b"future\n")
    raw = out.getvalue()
    gz = io.BytesIO()
    with gzip.GzipFile(fileobj=gz, mode="wb", mtime=0, filename="") as f:
        f.write(raw)
    return gz.getvalue()


def dos(year, month, day, hour, minute, second):
    return (year, month, day, hour, minute, second)


def zip_bytes():
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        def add(name, when, data=b"", mode=0o100644, extra=b""):
            info = zipfile.ZipInfo(name, date_time=when)
            info.create_system = 3
            info.external_attr = mode << 16
            info.extra = extra
            info.compress_type = zipfile.ZIP_DEFLATED if data else zipfile.ZIP_STORED
            z.writestr(info, data)

        add("z/", dos(2020, 9, 13, 12, 26, 40), mode=0o40755)
        # An extended timestamp (0x5455) field that Bazel ignores: the DOS
        # time in the JVM's time zone wins.
        ut = struct.pack("<HHBI", 0x5455, 5, 1, 1234567890)
        add("z/g.txt", dos(2020, 9, 13, 12, 26, 40), b"g\n", extra=ut)
        add("z/e.sh", dos(2021, 1, 1, 0, 0, 0), b"#!/bin/sh\n", mode=0o100755)
        add("z/odd.txt", dos(2022, 2, 3, 4, 5, 7), b"odd\n")
        add("z/link", dos(2020, 1, 1, 0, 0, 0), b"g.txt", mode=0o120777)
        add("z/zero.txt", dos(1980, 1, 1, 0, 0, 0), b"zero\n")
    data = bytearray(out.getvalue())
    # z/zero.txt's DOS date and time are all zero bits in both headers (an
    # invalid date: Bazel's ZipReader falls back to DOS_EPOCH).
    name = b"z/zero.txt"
    for signature, offset in ((b"PK\x03\x04", 10), (b"PK\x01\x02", 12)):
        at = 0
        while True:
            at = data.find(signature, at)
            if at < 0:
                break
            name_at = at + (30 if signature == b"PK\x03\x04" else 46)
            if data[name_at:name_at + len(name)] == name:
                data[at + offset:at + offset + 4] = b"\0\0\0\0"
            at += 4
    return bytes(data)


if __name__ == "__main__":
    with open("a.tar.gz", "wb") as f:
        f.write(tar_bytes())
    with open("b.zip", "wb") as f:
        f.write(zip_bytes())
