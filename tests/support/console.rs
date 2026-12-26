// Console text that differs between two runs of the same command (include!d
// by the tests that compare whole stderr streams).

/// `text` with the wall time of Bazel's `INFO: Elapsed time: X.XXXs` build
/// summary line replaced by `<T>`: the rest of a command's console output is
/// deterministic.
#[allow(dead_code)]
fn without_elapsed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.starts_with("INFO: Elapsed time: ") {
            out.push_str("INFO: Elapsed time: <T>s");
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// `text` with the `DEBUG: FILE:LINE:COL: ` lead of `print()` lines removed
/// (Bazel's DEBUG event of a print, crate::debug_print): for tests about
/// what a Starlark program printed, not where.
#[allow(dead_code)]
fn without_print_locations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        out.push_str(print_text(line));
    }
    out
}

/// One line without its `DEBUG: FILE:LINE:COL: ` lead (as it is without one).
#[allow(dead_code)]
fn print_text(line: &str) -> &str {
    let Some(rest) = line.strip_prefix("DEBUG: ") else {
        return line;
    };
    // FILE may hold ':' (a label); LINE:COL: is the first `:<digits>:<digits>: `.
    let bytes = rest.as_bytes();
    let mut at = 0;
    while let Some(found) = rest[at..].find(':') {
        let start = at + found + 1;
        let line_end = start
            + bytes[start..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
        if line_end > start && bytes.get(line_end) == Some(&b':') {
            let column = line_end + 1;
            let column_end = column
                + bytes[column..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
            if column_end > column && rest[column_end..].starts_with(": ") {
                return &rest[column_end + 2..];
            }
        }
        at = start;
    }
    line
}

/// The failure a command reported, as its error text (B106): native's
/// fatal `bazel-rs: <error>` report is gone; a target pattern phase or
/// analysis failure (and a missing input, `run`'s rejected target) ends
/// with genuine's console (docs/PROGRESS.md "Failed builds", compared
/// against the genuine capture by tests/fatal_console.rs). This is the
/// failure's root-cause events, each without its `ERROR: ` lead, joined by
/// newlines with a final one — the text native reported — without what
/// that console adds around them: `WARNING: Target pattern parsing failed.`
/// and `Skipping 'P': …` (the message follows), a rule error's
/// ConfiguredTargetFunction event (`LOC: Analysis of target 'L' (config: C)
/// failed`, one line), SkyframeErrorProcessor's abort message (kept when it
/// is the error: an incompatible target's), the build results,
/// BuildFailedException's repetition of a missing input's event, the
/// summary, `Build did NOT complete successfully` and the command's tail.
/// The lines before the first `ERROR:` line (warnings, prints) stay as they
/// are; a fatal `bazel-rs: ` report (a native limitation) too. Past the
/// first closing line (the abort message, the summary's elapsed time, the
/// completion) no root-cause event may follow: an event printed out of its
/// place fails the caller's test rather than joining the report.
#[allow(dead_code)]
fn failure_report(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    let first_error = lines
        .iter()
        .position(|line| line.starts_with("ERROR: "))
        .unwrap_or(lines.len());
    let mut out = String::new();
    for line in &lines[..first_error] {
        if *line != "WARNING: Target pattern parsing failed." {
            out.push_str(line);
            out.push('\n');
        }
    }
    let structural = |text: &str| {
        text == "Build did NOT complete successfully"
            || text == "Couldn't start the build. Unable to run tests"
            || text == "No test targets were found, yet testing was requested"
            || text == "Build failed. Not running target"
            || text.starts_with("command succeeded, but ")
            || (text.starts_with("Analysis of target '")
                && (text.ends_with("' failed; build aborted")
                    || text.ends_with("' failed; build aborted: Analysis failed")))
    };
    let mut events: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let mut closed = false;
    for line in &lines[first_error..] {
        if closed {
            if let Some(text) = line.strip_prefix("ERROR: ") {
                assert!(
                    structural(text),
                    "an ERROR event after the failure's closing lines: {line:?} in\n{stderr}"
                );
            }
            continue;
        }
        if let Some(text) = line.strip_prefix("ERROR: ") {
            events.extend(current.take());
            if structural(text) {
                closed = true;
                continue;
            }
            current = Some(text.to_owned());
        } else if line.starts_with("INFO: ")
            || line.starts_with("WARNING: ")
            || (line.starts_with("Target ")
                && (line.ends_with(" failed to build")
                    || line.ends_with(" up-to-date:")
                    || line.ends_with(" was skipped")))
            || line.starts_with("Use --verbose_failures")
            || *line == "FAILED: "
        {
            events.extend(current.take());
            closed |= line.starts_with("INFO: Elapsed time");
        } else if let Some(event) = &mut current {
            event.push('\n');
            event.push_str(line);
        }
    }
    events.extend(current.take());
    let configured = |event: &str| {
        !event.contains('\n')
            && event.contains("Analysis of target '")
            && event.contains("' (config: ")
            && event.ends_with(") failed")
    };
    let mut kept: Vec<String> = Vec::new();
    for event in events {
        let repeated = kept
            .iter()
            .any(|earlier| earlier.replacen(": ", " ", 1) == event);
        if event.starts_with("Skipping '") || configured(&event) || repeated {
            continue;
        }
        kept.push(event);
    }
    for event in kept {
        out.push_str(&event);
        out.push('\n');
    }
    out
}
