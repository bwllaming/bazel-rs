//! B100 (docs/OSS_CORPUS.md): DownloadManager's rounds, pinned by a genuine
//! capture (tests/fixtures/download_rounds: capture.py,
//! reference_receipt.json).
//!
//! A download whose mirrors fail with a socket-level error — a refused
//! connection, java.net.ConnectException — is tried again as a whole
//! `--experimental_repository_downloader_retries` (default 5) more times,
//! without a pause between rounds (DownloadManager.java:339-394; the
//! aggregated failure's suppressed per-mirror failures count, so a round in
//! which one mirror was refused and another answered 404 is retried too).
//! Every round's mirrors make their HttpConnector attempts
//! (`--http_connector_attempts`, with its backoff) and report HttpDownloader's
//! warning, so the warnings count the rounds. bazel-rs tried once.
//!
//! Every replayed row of the receipt runs on a fresh cache against closed
//! loopback ports and a loopback server answering 404, and is compared: the
//! exit code, the `WARNING: Download from …` lines and the error's
//! `Error downloading […] to …` text (the destination up to `/external/`
//! normalized; the frames around it differ, docs/BAZELRC.md). The row with
//! the default options (genuine 81.6 s: 6 rounds of 8 attempts) is not
//! replayed; `refused_backoff` (4 rounds of 3 attempts) must take at least
//! the attempts' backoff (100 + 200 ms jittered by at least 0.75, per
//! round).
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/download_rounds")
}

/// A closed loopback port: held by a connected socket (Linux refuses to
/// bind a port a connected socket holds), so a connection to it is refused
/// and nothing else listens on it meanwhile.
fn closed_port() -> (TcpStream, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let held = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let port = held.local_addr().unwrap().port();
    (held, port)
}

/// A loopback server answering every request with `404 Not Found`.
fn missing_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    port
}

/// capture.py's `normalize`: the warnings in order, the distinct
/// `Error downloading` texts.
fn normalize(text: &str, ports: &[(&str, u16)]) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut errors = std::collections::BTreeSet::new();
    for line in text.lines() {
        let mut line = line.to_owned();
        for (name, port) in ports {
            line = line.replace(&format!("127.0.0.1:{port}"), &format!("127.0.0.1:<{name}>"));
        }
        if line.starts_with("WARNING: Download from") {
            warnings.push(line);
        } else if let Some(start) = line.find("Error downloading [") {
            let error = &line[start..];
            if let Some((head, tail)) = error.split_once(" to ")
                && let Some((_, rest)) = tail.split_once("/external/")
            {
                errors.insert(format!("{head} to <OUT>/external/{rest}"));
            }
        }
    }
    (warnings, errors.into_iter().collect())
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn refused_downloads_are_tried_again_in_rounds_like_genuine() {
    let receipt: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture_dir().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["reference"], "bazel 9.3.1");
    let scratch = tempfile::Builder::new()
        .prefix("download-rounds-")
        .tempdir_in(crate::test_temp::root())
        .unwrap();
    let ws = scratch.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    for entry in fs::read_dir(fixture_dir().join("workspace")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), ws.join(entry.file_name())).unwrap();
    }
    let missing = missing_server();
    let rows = receipt["rows"].as_object().unwrap();
    let mut mismatches = Vec::new();
    let mut replayed = 0;
    for (name, row) in rows {
        if !row["replayed"].as_bool().unwrap() {
            continue;
        }
        replayed += 1;
        let (_one, port1) = closed_port();
        let (_two, port2) = closed_port();
        let ports = [("PORT1", port1), ("PORT2", port2), ("PORT404", missing)];
        let urls: Vec<String> = strings(&row["urls"])
            .iter()
            .map(|url| {
                let mut url = url.clone();
                for (name, port) in ports {
                    url = url.replace(&format!("<{name}>"), &port.to_string());
                }
                format!("\"http://127.0.0.1:{url}/f\"")
            })
            .collect();
        fs::write(
            ws.join("MODULE.bazel"),
            format!(
                "r = use_repo_rule(\"//:repo.bzl\", \"r\")\nr(name = \"x\", urls = [{}])\n",
                urls.join(", ")
            ),
        )
        .unwrap();
        let flags = strings(&row["flags"]);
        let mut args = vec!["build", "--lockfile_mode=off"];
        args.extend(flags.iter().map(String::as_str));
        args.push("@x//:all");
        let cache = scratch.path().join("cases").join(name);
        let started = std::time::Instant::now();
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "300s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args([
                "--ignore_all_rc_files",
                &format!("--cache-dir={}", cache.display()),
            ])
            .args(with_explicit_modules(&args))
            .current_dir(&ws)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        assert_ne!(output.status.code(), Some(124), "{name}: CLI timed out");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (warnings, errors) = normalize(&stderr, &ports);
        let code = i64::from(output.status.code().unwrap_or(-1));
        let expected_code = row["exit_code"].as_i64().unwrap();
        let expected_warnings = strings(&row["warnings"]);
        let expected_errors = strings(&row["errors"]);
        if code != expected_code || warnings != expected_warnings || errors != expected_errors {
            mismatches.push(format!(
                "{name} {flags:?}: exit {code} (genuine {expected_code})\nwarnings {warnings:#?}\n\
                 genuine {expected_warnings:#?}\nerrors {errors:#?}\ngenuine {expected_errors:#?}\n\
                 full stderr:\n{stderr}"
            ));
        }
        if name == "refused_backoff" {
            // 4 rounds, each with the backoff of its 3 attempts.
            let floor = std::time::Duration::from_millis(4 * 300 * 3 / 4);
            assert!(elapsed >= floor, "{name}: {elapsed:?} < {floor:?}");
        }
    }
    assert_eq!(replayed, 8);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}
