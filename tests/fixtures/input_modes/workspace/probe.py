"""What an action, a tool's runfiles or a test's runfiles present for each
input: probe.py <kind> <base> <out or -> [--tar T --zip Z --archived=K...]
key=path...  Prints (and writes to <out>) one line per input:

  <kind>_<key>: lstat=<file|symlink|dir|missing> link=<-|abs|rel:<text>>
      chain=<-|abs|rel:<text>> mode=<octal> mtime=<fixed|recent|other>
      [cp=<octal> cp_p=<octal>/<mtime>]

`link` is the path's own link text, `chain` the link text of what an
absolute link names (genuine's sandbox symlink to a source that is itself a
symlink); mode and mtime are `stat` (following links). Inputs of an action
are also copied with cp and cp -p (the copies' modes, and cp -p's mtime);
the --archived inputs are added to a tar and a zip (following links, as
rules_pkg and zipper do) whose sha256 and members are printed.
"""
import hashlib, os, shutil, stat, subprocess, sys, tarfile, tempfile, time, zipfile

FIXED = 1000000000
NOW = time.time()


def when(mtime):
    if int(mtime) == FIXED:
        return "fixed"
    return "recent" if abs(NOW - mtime) < 86400 else "other"


def link(path):
    text = os.readlink(path)
    return "abs" if os.path.isabs(text) else "rel:" + text


def describe(path):
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return "lstat=missing"
    kind = "symlink" if stat.S_ISLNK(st.st_mode) else "dir" if stat.S_ISDIR(st.st_mode) else "file"
    own = chain = "-"
    if kind == "symlink":
        own = link(path)
        target = os.readlink(path)
        if os.path.isabs(target) and os.path.islink(target):
            chain = link(target)
    try:
        st = os.stat(path)
        shown = f"mode={stat.S_IMODE(st.st_mode):o} mtime={when(st.st_mtime)}"
    except FileNotFoundError:
        shown = "mode=- mtime=-"
    return f"lstat={kind} link={own} chain={chain} {shown}"


def copies(path, scratch, key):
    if not os.path.isfile(path):
        return ""
    plain = os.path.join(scratch, key + ".cp")
    kept = os.path.join(scratch, key + ".cpp")
    subprocess.run(["cp", path, plain], check=True)
    subprocess.run(["cp", "-p", path, kept], check=True)
    st = os.stat(kept)
    return (f" cp={stat.S_IMODE(os.stat(plain).st_mode):o}"
            f" cp_p={stat.S_IMODE(st.st_mode):o}/{when(st.st_mtime)}")


def main():
    kind, base, out = sys.argv[1:4]
    tar_path = zip_path = None
    archived, pairs = [], []
    rest = iter(sys.argv[4:])
    for arg in rest:
        if arg == "--tar":
            tar_path = next(rest)
        elif arg == "--zip":
            zip_path = next(rest)
        elif arg.startswith("--archived="):
            archived.append(arg.split("=", 1)[1])
        else:
            pairs.append(arg.split("=", 1))
    lines = []
    scratch = tempfile.mkdtemp()
    for key, path in pairs:
        full = os.path.join(base, path)
        extra = copies(full, scratch, key) if kind == "input" else ""
        lines.append(f"{kind}_{key}: {describe(full)}{extra}")
    shutil.rmtree(scratch)
    paths = dict(pairs)
    if tar_path:
        with tarfile.open(tar_path, "w", format=tarfile.GNU_FORMAT, dereference=True) as tar:
            for key in archived:
                info = tar.gettarinfo(os.path.join(base, paths[key]), arcname=key)
                info.mtime = int(info.mtime)
                with open(os.path.join(base, paths[key]), "rb") as f:
                    tar.addfile(info, f)
        with tarfile.open(tar_path) as tar:
            for member in tar.getmembers():
                lines.append(f"tar_{member.name}: mode={member.mode:o} mtime={when(member.mtime)}"
                             f" uid_is_own={member.uid == os.getuid()}")
        lines.append("tar_sha256: " + hashlib.sha256(open(tar_path, "rb").read()).hexdigest()[:16])
        lines.append("tar_sha256_by_mode_and_mtime: " + hashlib.sha256(
            "".join(f"{m.name}{m.mode}{m.mtime}{m.size}" for m in tarfile.open(tar_path)).encode()).hexdigest()[:16])
    if zip_path:
        with zipfile.ZipFile(zip_path, "w") as z:
            for key in archived:
                z.write(os.path.join(base, paths[key]), arcname=key)
        with zipfile.ZipFile(zip_path) as z:
            for info in z.infolist():
                lines.append(f"zip_{info.filename}: mode={info.external_attr >> 16:o}")
        lines.append("zip_sha256: " + hashlib.sha256(open(zip_path, "rb").read()).hexdigest()[:16])
    if tar_path and zip_path:
        # The same archives of the sources alone (their bytes are compared
        # whole: modes and mtimes included).
        sources = [key for key in archived if key.startswith("s")]
        scratch = tempfile.mkdtemp()
        tar_sources, zip_sources = os.path.join(scratch, "s.tar"), os.path.join(scratch, "s.zip")
        with tarfile.open(tar_sources, "w", format=tarfile.GNU_FORMAT, dereference=True) as tar:
            for key in sources:
                info = tar.gettarinfo(os.path.join(base, paths[key]), arcname=key)
                info.mtime = int(info.mtime)
                with open(os.path.join(base, paths[key]), "rb") as f:
                    tar.addfile(info, f)
        with zipfile.ZipFile(zip_sources, "w") as z:
            for key in sources:
                z.write(os.path.join(base, paths[key]), arcname=key)
        for name, path in (("tar", tar_sources), ("zip", zip_sources)):
            lines.append(f"{name}_sources_sha256: "
                         + hashlib.sha256(open(path, "rb").read()).hexdigest()[:16])
        shutil.rmtree(scratch)
    text = "".join(line + "\n" for line in lines)
    sys.stdout.write(text)
    if out != "-":
        with open(out, "w") as f:
            f.write(text)


main()
