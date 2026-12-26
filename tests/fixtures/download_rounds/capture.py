#!/usr/bin/env python3
"""Genuine (or native) capture of B100: DownloadManager's rounds.

A download whose mirrors fail with a socket-level error (a refused
connection: java.net.ConnectException, a SocketException) is tried again
as a whole `--experimental_repository_downloader_retries` (default 5) more
times, without a pause between rounds (DownloadManager.java:339-394,
shouldRetryDownload: the aggregated failure's suppressed per-mirror
failures count too). Each round's mirrors make their HttpConnector attempts
(`--http_connector_attempts`, default 8, with its backoff) and each failed
mirror prints HttpDownloader's warning (`Download from URL failed: class C
MSG`), so the warnings count the rounds.

The workspace (workspace/) has a repository rule downloading `urls` with a
checksum; MODULE.bazel is written per case with closed loopback ports
(<PORT1>, <PORT2>) and a loopback server answering 404 (<PORT404>). Every
case runs on a fresh output base (genuine) or cache (native) and records
the exit code, the warnings, the error's `Error downloading ...` text (the
destination up to `/external/` as <OUT>) and the elapsed time.

  capture.py --bazel <genuine bazel 9.3.1> --scratch <dir>     (genuine)
  capture.py --native <bazel-rs> --scratch <dir>               (native)
"""
import argparse, http.server, json, os, re, shutil, socket, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))

# (row name, urls, flags, replayed by tests/download_rounds.rs)
CASES = [
    ("refused_attempts1", ["<PORT1>"], ["--http_connector_attempts=1"], True),
    ("refused_retries2", ["<PORT1>"],
     ["--http_connector_attempts=2", "--experimental_repository_downloader_retries=2"], True),
    ("refused_retries0", ["<PORT1>"],
     ["--http_connector_attempts=1", "--experimental_repository_downloader_retries=0"], True),
    ("refused_retries_negative", ["<PORT1>"],
     ["--http_connector_attempts=1", "--experimental_repository_downloader_retries=-1"], True),
    ("two_refused_mirrors", ["<PORT1>", "<PORT2>"], ["--http_connector_attempts=1"], True),
    ("refused_then_missing", ["<PORT1>", "<PORT404>"], ["--http_connector_attempts=1"], True),
    ("missing_only", ["<PORT404>"], ["--http_connector_attempts=1"], True),
    ("refused_backoff", ["<PORT1>"],
     ["--http_connector_attempts=3", "--experimental_repository_downloader_retries=3"], True),
    # The defaults: 6 rounds of 8 attempts (about 85 s); not replayed.
    ("refused_defaults", ["<PORT1>"], [], False),
]


def closed_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Missing(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(404, "Not Found")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


def normalize(text, ports):
    lines = []
    for line in text.splitlines():
        for name, port in ports.items():
            line = line.replace(f"127.0.0.1:{port}", f"127.0.0.1:<{name}>")
        if line.startswith("WARNING: Download from"):
            lines.append(line)
            continue
        found = re.search(r"Error downloading \[[^\]]*\] to (\S*)/external/(\S*)", line)
        if found:
            lines.append(line[found.start():].replace(found.group(1), "<OUT>"))
    # The error is printed twice by genuine (the rule's traceback and the
    # build's); once natively: the distinct texts.
    errors = sorted({line for line in lines if line.startswith("Error downloading")})
    return [line for line in lines if line.startswith("WARNING:")], errors


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bazel")
    parser.add_argument("--native")
    parser.add_argument("--scratch", required=True)
    parser.add_argument("--only", default="")
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        subprocess.run(["chmod", "-R", "u+w", scratch], check=True)
        shutil.rmtree(scratch)
    os.makedirs(scratch)
    ws = os.path.join(scratch, "ws")
    shutil.copytree(os.path.join(HERE, "workspace"), ws)
    home = os.path.join(scratch, "home")
    os.makedirs(home)
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "BAZEL_RS_MAX_MEMORY_MB": "4096"}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
        if name in os.environ:
            env[name] = os.environ[name]
    # Loopback stays direct.
    env["NO_PROXY"] = env["no_proxy"] = "127.0.0.1,localhost"
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Missing)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    rows = {}
    for name, urls, flags, replayed in CASES:
        if args.only and name not in args.only.split(","):
            continue
        ports = {"PORT1": closed_port(), "PORT2": closed_port(), "PORT404": server.server_address[1]}
        real = [u.replace("<PORT1>", str(ports["PORT1"])).replace("<PORT2>", str(ports["PORT2"]))
                .replace("<PORT404>", str(ports["PORT404"])) for u in urls]
        listed = ", ".join(f'"http://127.0.0.1:{u}/f"' for u in real)
        with open(os.path.join(ws, "MODULE.bazel"), "w") as f:
            f.write('r = use_repo_rule("//:repo.bzl", "r")\n')
            f.write(f"r(name = \"x\", urls = [{listed}])\n")
        case = os.path.join(scratch, "cases", name)
        if args.bazel:
            argv = [args.bazel, "--nosystem_rc", "--nohome_rc", "--noworkspace_rc",
                    f"--output_user_root={scratch}/our", f"--output_base={case}", "--batch",
                    "--host_jvm_args=-Xmx6g", "build", f"--repository_cache={scratch}/repocache",
                    "--lockfile_mode=off"]
        else:
            argv = [args.native, "--ignore_all_rc_files", f"--cache-dir={case}", "build",
                    "--lockfile_mode=off"]
            argv += os.environ.get("NATIVE_FLAGS", "").split()
        argv += flags + ["@x//:all"]
        started = time.monotonic()
        run = subprocess.run(argv, cwd=ws, env=env, capture_output=True, text=True)
        elapsed = time.monotonic() - started
        warnings, errors = normalize(run.stderr, ports)
        rows[name] = {
            "urls": urls,
            "flags": flags,
            "replayed": replayed,
            "exit_code": run.returncode,
            "warnings": warnings,
            "errors": errors,
            "elapsed_s": round(elapsed, 1),
        }
        print(f"{name}: exit {run.returncode}, {len(warnings)} warnings, {elapsed:.1f} s",
              file=sys.stderr)
    server.shutdown()
    version = subprocess.run([args.bazel, "--version"], capture_output=True,
                             text=True).stdout.strip() if args.bazel else "native"
    subprocess.run(["chmod", "-R", "u+w", scratch])
    json.dump({"reference": version, "rows": rows}, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
