//! The console of a command whose target pattern phase or analysis failed
//! without `--keep_going` (B106; genuine 9.3.1 capture
//! tests/fixtures/fatal_console, docs/PROGRESS.md "Failed builds").
//!
//! Genuine reports such a failure through its events, then the command's
//! closing lines: the loading phase's `WARNING: Target pattern parsing
//! failed.` and `ERROR: Skipping 'P': MESSAGE`, or the analysis's root
//! causes and SkyframeErrorProcessor's `Analysis of target 'L' failed; build
//! aborted[: CAUSE]`, then BuildSummaryStatsModule's `INFO: N processes.`,
//! `ERROR: Build did NOT complete successfully` and the command's tail.
//! This module holds the text decisions; the CLI prints them.

/// The events of a native error text, each printed as `ERROR: EVENT`
/// ([`printed`]).
///
/// Native errors join several events with a newline (a missing package's
/// lookup error and the edge that referenced it, a target's rule errors);
/// genuine prints each as its own event. An event starts at a line located
/// at a BUILD, `.bzl` or module file (`/w/pkg/BUILD.bazel:12:8: …`,
/// `/w/pkg/BUILD.bazel: …`); every other line continues the event before it
/// (a visibility error's lines, a traceback, a cycle). Each event is its
/// text without the newline that separates it from the next one; the last
/// keeps the error's trailing newlines (a select() error's message ends
/// with one, which genuine prints as an empty line).
pub fn events(error: &str) -> Vec<&str> {
    let mut events = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    // The previous line was a located event or a loading message after one.
    let mut anchored = false;
    for line in error.split_inclusive('\n') {
        let located = starts_event(line);
        let loading = starts_loading_message(line) && (anchored || offset == 0);
        if offset > start && (located || loading) {
            events.push(&error[start..offset - 1]);
            start = offset;
        }
        anchored = located || loading;
        offset += line.len();
    }
    events.push(&error[start..]);
    events
}

/// Whether `line` starts a loading failure's own message after a package's
/// events (B107: a BUILD file's syntax errors, then the pattern's `no such
/// target '…'`, `package contains errors: …`, `Error evaluating '…'` or
/// `error loading package '…'`): unlocated, but its own event when the
/// line before it is a located event or another such message ([`events`];
/// never inside an event's text, a fail() message's lines).
fn starts_loading_message(line: &str) -> bool {
    [
        "no such target '",
        // A missing package's own event before its edge, also after another
        // rule's edge (B121: a rule's several missing dependencies).
        "no such package '",
        "package contains errors: ",
        "Error evaluating '",
        "error loading package '",
        "error loading package under directory '",
        "while parsing '",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// An event as UiEventHandler prints it after its kind: the message, then
/// a newline unless it ends with one (the line's text without its last
/// newline).
pub fn printed(event: &str) -> &str {
    event.strip_suffix('\n').unwrap_or(event)
}

/// Whether `line` is located at a build file: an absolute path ending in a
/// BUILD, `.bzl`, `.scl`, MODULE.bazel, REPO.bazel or WORKSPACE file, then
/// `: ` or `:LINE[:COLUMN]: `.
fn starts_event(line: &str) -> bool {
    if !line.starts_with('/') {
        return false;
    }
    let Some(colon) = line.find(':') else {
        return false;
    };
    let path = &line[..colon];
    let file = path.rsplit('/').next().unwrap_or(path);
    let build_file = matches!(
        file,
        "BUILD" | "BUILD.bazel" | "MODULE.bazel" | "REPO.bazel" | "WORKSPACE" | "WORKSPACE.bazel"
    ) || file.ends_with(".bzl")
        || file.ends_with(".scl");
    if !build_file {
        return false;
    }
    let mut rest = &line[colon..];
    // `:LINE` and `:COLUMN`.
    for _ in 0..2 {
        let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            break;
        }
        rest = &rest[1 + digits..];
    }
    rest.starts_with(": ")
}

/// The label of the target whose own analysis reported `event` (located or
/// not): RuleContext's `in [ATTR attribute of] KIND rule L: …`, a toolchain
/// resolution's `While resolving toolchains for target L (C): …`, native's
/// `analysis of L: …` (a rule implementation's Starlark error),
/// ConfiguredTargetFunction's `Analysis of target 'L' (config: C) failed`,
/// and the select() errors of L (`configurable attribute "A" in L doesn't
/// match this configuration…`, `C is not a valid select() condition for
/// L.`, `errors encountered resolving select() keys for L`).
pub fn failing_target(event: &str) -> Option<&str> {
    let message = unlocated(event);
    let first_line = message.lines().next().unwrap_or("");
    if let Some(rest) = message.strip_prefix("While resolving toolchains for target ") {
        return rest.split_once(" (").map(|(label, _)| label);
    }
    if let Some(rest) = message.strip_prefix("analysis of ") {
        return rest.split_once(": ").map(|(label, _)| label);
    }
    if let Some(rest) = message.strip_prefix("Analysis of target '")
        && let Some((label, tail)) = rest.split_once("' (config: ")
        && tail.ends_with(") failed")
    {
        return Some(label);
    }
    if let Some(label) = first_line.strip_prefix("errors encountered resolving select() keys for ")
    {
        return Some(label.trim_end());
    }
    if let Some(rest) = first_line.strip_prefix("configurable attribute \"")
        && let Some((_, rest)) = rest.split_once("\" in ")
    {
        return rest.split_once(" doesn't match").map(|(label, _)| label);
    }
    if let Some((_, label)) = first_line.split_once(" is not a valid select() condition for ") {
        return Some(label.trim_end().trim_end_matches('.'));
    }
    rule_error_target(event)
}

/// The label of the target whose RuleContext reported `event` (`in [ATTR
/// attribute of] KIND rule L: …`, located or not).
fn rule_error_target(event: &str) -> Option<&str> {
    let rest = unlocated(event).strip_prefix("in ")?;
    let first_line = rest.lines().next()?;
    let words: Vec<&str> = first_line.split(' ').collect();
    words.windows(2).find_map(|pair| match pair {
        ["rule", label] if label.len() > 1 && label.ends_with(':') => {
            Some(&label[..label.len() - 1])
        }
        _ => None,
    })
}

/// `event` without its `LOCATION: ` prefix.
pub fn unlocated(event: &str) -> &str {
    if !starts_event(event) {
        return event;
    }
    let colon = event.find(':').unwrap_or(0);
    let mut rest = &event[colon..];
    for _ in 0..2 {
        let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            break;
        }
        rest = &rest[1 + digits..];
    }
    rest.strip_prefix(": ").unwrap_or(rest)
}

/// Whether the analysis error is a missing dependency (TargetUtils
/// .formatMissingEdge: a dependency that is no target, or whose package
/// does not load): a loading root cause, whose consumer's analysis fails
/// with `Analysis failed` (genuine: `build aborted: Analysis failed`,
/// `--keep_going`'s `Analysis failed` line and `there were loading phase
/// errors`).
pub fn missing_edge(error: &str) -> bool {
    events(error).iter().any(|event| {
        let message = unlocated(event);
        (message.starts_with("no such target '")
            || message.starts_with("no such package '")
            // A target of a package with errors (B116, TargetProducer).
            || (message.starts_with("Target '")
                && message.contains("' contains an error and its package is in error")))
            && message.contains(" and referenced by '")
            || message.starts_with("every rule of type ")
                && message.contains(" implicitly depends upon the target '")
    })
}

/// Whether the analysis error has a loading root cause
/// (SkyframeErrorProcessor: a LoadingFailedCause, which makes a
/// `--keep_going` command end with `there were loading phase errors`,
/// BuildView.createAnalysisFailureDetail): a dependency that is no target
/// of a package that loaded (MissingEdgeError of a NoSuchTargetException,
/// DependencyProducer), also through an implicit attribute or a toolchain;
/// a dependency in a package with errors (TargetProducer: `Target 'L'
/// contains an error and its package is in error`); a dependency in a
/// repository that failed to fetch (RepositoryFetchException: `… which
/// failed to fetch.`). A dependency whose package does not exist or whose
/// repository cannot be resolved (a NoSuchPackageException: `no such
/// package '…'`) is an analysis root cause (AnalysisFailedCause: `not all
/// targets were analyzed`; B113, genuine 9.3.1:
/// tests/fixtures/unresolved_repo_deps).
pub fn loading_root_cause(error: &str) -> bool {
    events(error).iter().any(|event| {
        let message = unlocated(event);
        let referenced = message.contains(" and referenced by '");
        (message.starts_with("no such target '") && referenced)
            || (message.starts_with("Target '")
                && message.contains("' contains an error and its package is in error")
                && referenced)
            || (message.starts_with("every rule of type ")
                && message.contains(" implicitly depends upon the target '")
                && message
                    .contains(", but this target could not be found because of: no such target '"))
            || (message.starts_with("Target '")
                && message.contains("' depends on toolchain '")
                && message.contains("', which cannot be found: no such target '"))
            || (message.contains(" in repository @") && message.contains(" which failed to fetch."))
    })
}

/// Whether the analysis error is a dependency cycle (genuine reports the
/// cycle and aborts without a cause: `build aborted`): an event whose first
/// line ends with native's `cycle in dependency graph:` (the cycle's lines
/// follow), not a message that merely contains the words.
pub fn cycle(error: &str) -> bool {
    heads(error).any(|head| head.ends_with("cycle in dependency graph:"))
}

/// The first line of each event of `error` without its location: what
/// native words itself, where a rule's or macro's own text (a fail()
/// message in a traceback, a print) never starts.
fn heads(error: &str) -> impl Iterator<Item = &str> {
    events(error)
        .into_iter()
        .map(|event| unlocated(event).lines().next().unwrap_or(""))
}

/// Whether `error` keeps native's fatal `bazel-rs: <error>` report rather
/// than genuine's console (main's `genuine_failure`): one of its events
/// says, in its own first line, that it is a native limitation (`unsupported
/// …`, `… options are never silently ignored`, `… is not implemented in the
/// native profile`, `… accepted at load time but not analyzed by the native
/// profile`, the explicit-module profile's `--experimental-builtin-modules
/// =false`), an internal error (`internal error: …`) or a host budget's
/// (`… limit exceeded`). A rule's fail() text below a traceback's first
/// line (`fail("rate limit exceeded")`) is no such report.
pub fn native_report(error: &str) -> bool {
    heads(error).any(|head| {
        head.starts_with("unsupported ")
            || head.contains("options are never silently ignored")
            || head.contains("not implemented in the native profile")
            || head.contains("not analyzed by the native profile")
            || head.contains("--experimental-builtin-modules=false")
            || (head.contains("internal error")
                // Bazel's own parser report of a file nested too deep (B109,
                // crate::bazel_syntax::stack_overflow) is genuine's text.
                && !head.contains("internal error: stack overflow in Starlark parser."))
            || head.contains("limit exceeded")
    })
}

/// Whether `error` names where it happened: one of its events is located at
/// a build file or names its target ([`failing_target`]: an analysis error
/// of a target), or it is a missing dependency or SkyframeErrorProcessor's
/// abort message. An analysis failure that is none of them (a top-level
/// configuration's: a missing `--platforms` target) keeps native's report.
pub fn names_a_target(error: &str) -> bool {
    // A target platform that failed to resolve (PlatformLookupUtil's
    // InvalidPlatformException, the loading exception of a missing one) is
    // the top-level configuration's failure, whatever events precede it.
    // (Native's own last lines: the NoSuchThingException's class name, or
    // crate::platforms::not_a_platform's sentence.)
    let last_line = error.trim_end().lines().last().unwrap_or("");
    if last_line.starts_with("com.google.devtools.build.lib.packages.")
        || (last_line.starts_with("Target ")
            && last_line
                .ends_with(" was referenced as a platform, but does not provide PlatformInfo"))
    {
        return false;
    }
    events(error)
        .iter()
        .any(|event| starts_event(event) || failing_target(event).is_some())
        || missing_edge(error)
        || is_abort_message(error)
}

/// Whether `error` already is SkyframeErrorProcessor's abort message
/// (`Analysis of target 'L' failed; build aborted: MESSAGE`; the engine
/// words some failures so, an incompatible target among them).
pub fn is_abort_message(error: &str) -> bool {
    error.starts_with("Analysis of target '") && error.contains("' failed; build aborted")
}

/// SkyframeErrorProcessor's abort message for an analysis failure
/// (ViewCreationFailedException: `Analysis of target 'L' failed; build
/// aborted`, then `: CAUSE` when the cause has a message): `Analysis
/// failed` when a dependency failed (the requested target's own
/// ConfiguredValueCreationException wraps it) or is missing, nothing for
/// the requested target's own error (its message was reported as an event
/// already) or a cycle. `requested` are the requested labels as printed
/// (Label.toString); the target named is the first one the error mentions,
/// else the first one. None when the error carries the message already or
/// nothing was requested.
pub fn analysis_aborted(error: &str, requested: &[String]) -> Option<String> {
    if is_abort_message(error) {
        return None;
    }
    let label = requested
        .iter()
        .find(|label| mentions(error, label))
        .or_else(|| requested.first())?;
    // The failing target is the last event's that names one (a select()
    // key's failure is reported by the config_setting, then as the
    // requested target's own `errors encountered resolving select() keys`).
    let owner = events(error)
        .iter()
        .rev()
        .find_map(|event| failing_target(event));
    let dependency =
        !cycle(error) && (missing_edge(error) || owner.is_some_and(|failing| failing != label));
    Some(format!(
        "Analysis of target '{label}' failed; build aborted{}",
        if dependency { ": Analysis failed" } else { "" }
    ))
}

/// The requested labels as the abort message names them (Label.toString).
pub fn label_texts(labels: &[crate::label::Label]) -> Vec<String> {
    labels
        .iter()
        .map(crate::rule_declarations::canonical_form)
        .collect()
}

/// ConfiguredTargetFunction (:479-503): a target whose creation reported
/// rule errors (RuleContext's `in [ATTR attribute of] KIND rule L: …`
/// events: a visibility error, a prerequisite's, a native rule factory's)
/// fails with `Analysis of target 'L' (config: C) failed` at its location,
/// printed as one more event (genuine 9.3.1 capture
/// tests/fixtures/fatal_console, with and without `--keep_going`). `error`
/// with that event appended when its first event is `label`'s own rule
/// error (not a cycle, which genuine reports without it); `short_config`
/// is the configuration's short id. Idempotent.
pub fn with_configured_failure(
    error: String,
    label: &str,
    location: Option<&str>,
    short_config: &str,
) -> String {
    let first = events(&error).first().copied().unwrap_or("");
    if rule_error_target(first) != Some(label) || cycle(&error) {
        return error;
    }
    let line = format!("Analysis of target '{label}' (config: {short_config}) failed");
    if error.contains(&line) {
        return error;
    }
    match location {
        Some(location) => format!("{error}\n{location}: {line}"),
        None => format!("{error}\n{line}"),
    }
}

/// `error` without its ConfiguredTargetFunction events
/// ([`with_configured_failure`]): where Bazel wraps the
/// ConfiguredValueCreationException instead of reporting it (a target
/// platform's InvalidPlatformException).
pub fn without_configured_failures(error: &str) -> String {
    events(error)
        .into_iter()
        .filter(|event| {
            let message = unlocated(event);
            !(message.starts_with("Analysis of target '")
                && message.contains("' (config: ")
                && message.ends_with(") failed"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `text` names `label` (not as the prefix of a longer label).
fn mentions(text: &str, label: &str) -> bool {
    text.match_indices(label).any(|(index, _)| {
        text[index + label.len()..]
            .chars()
            .next()
            .is_none_or(|next| !(next.is_alphanumeric() || "_-./+@~".contains(next)))
    })
}

/// The exception message of a missing edge `event`
/// (TargetUtils.formatMissingEdge appends ` and referenced by 'R'` to it):
/// a NoSuchTargetException's or NoSuchPackageException's, a target of a
/// package with errors' (`Target 'L' contains an error and its package is
/// in error: ` and the package's error, `first`); `None` for any other
/// event (an implicit dependency's is the first event's).
fn edge_cause(event: &str, first: &str) -> Option<String> {
    let message = unlocated(event);
    let (cause, referenced) = message.rsplit_once(" and referenced by '")?;
    if !referenced.ends_with('\'') || referenced[..referenced.len() - 1].contains('\'') {
        return None;
    }
    if cause.starts_with("no such target '") || cause.starts_with("no such package '") {
        return Some(cause.to_owned());
    }
    if cause.starts_with("Target '")
        && cause.ends_with("' contains an error and its package is in error")
    {
        return Some(format!("{cause}: {}", unlocated(first)));
    }
    None
}

/// The message of the build's failure detail (BuildFinished) for an
/// analysis failure (ViewCreationFailedException's FailureDetail,
/// SkyframeErrorProcessor.maybeContextualizeFailureDetail): the abort
/// message `aborted` (without its `: Analysis failed`) and the root cause's
/// own message: a rule error's `Analysis of target 'L' (config: C) failed`,
/// a toolchain resolution's message, else the first event without its
/// location; `… build aborted due to cycle` for a cycle. An error that is
/// the abort message itself is its own detail.
pub fn analysis_failure_detail(error: &str, aborted: Option<&str>) -> String {
    let Some(aborted) = aborted else {
        return error.to_owned();
    };
    let aborted = aborted.strip_suffix(": Analysis failed").unwrap_or(aborted);
    if cycle(error) {
        return format!("{aborted} due to cycle");
    }
    let events = events(error);
    fn configured(message: &&str) -> bool {
        message.starts_with("Analysis of target '") && message.ends_with(" failed")
    }
    // The requested target's own cause: its ConfiguredValueCreationException
    // (a rule error), else its last own event (a select() key's failure);
    // a dependency's failure is the first event (a missing dependency's
    // lookup error, a dependency's rule error: genuine `build_two_dep_fail`).
    let requested = aborted
        .strip_prefix("Analysis of target '")
        .and_then(|rest| rest.split_once("' failed"))
        .map(|(label, _)| label);
    let own: Vec<&str> = events
        .iter()
        .filter(|event| requested.is_some() && failing_target(event) == requested)
        .map(|event| unlocated(event))
        .collect();
    // A dependency's missing edge: its exception's message (the edge
    // without `and referenced by 'R'`; B122, genuine 9.3.1: a dependency on
    // a package that does not parse reports the missing target's
    // NoSuchTargetException, not the package's syntax error).
    let edge = own
        .is_empty()
        .then(|| events.iter().find_map(|event| edge_cause(event, events[0])))
        .flatten();
    let cause = own
        .iter()
        .find(|message| configured(message))
        .or(own.last())
        .copied()
        .or(edge.as_deref())
        .or_else(|| events.first().map(|event| unlocated(event)))
        .unwrap_or(error);
    let cause = match cause.strip_prefix("While resolving toolchains for target ") {
        Some(rest) => rest.split_once("): ").map_or(cause, |(_, message)| message),
        None => cause,
    };
    // A dependency's NoSuchPackageException: its DetailedExitCode's message
    // has no `no such package 'P': ` (PackageLookupFunction's
    // BuildFileNotFoundException, a repository that cannot be resolved;
    // B113, genuine 9.3.1: tests/fixtures/unresolved_repo_deps).
    let cause = match cause.strip_prefix("no such package '") {
        Some(rest) => rest.split_once("': ").map_or(cause, |(_, message)| message),
        None => cause,
    };
    format!("{aborted}: {cause}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const VISIBILITY: &str = "/w/BUILD.bazel:28:8: in genrule rule //:invisible: Visibility error:\n\
        target '//sub:private' is not visible from\ntarget '//:invisible'\n\
        Recommendation: modify the visibility declaration";

    /// B113: a missing target of a package that loads (also through an
    /// implicit attribute or a toolchain), a target of a package with
    /// errors and a repository that failed to fetch are loading root
    /// causes; a dependency's package that does not exist or whose
    /// repository cannot be resolved is an analysis root cause. Both are
    /// missing edges (`Analysis failed`), and both detail messages are
    /// genuine's.
    #[test]
    fn loading_root_causes_are_missing_targets_not_missing_packages() {
        let target = "/w/sub/BUILD.bazel: no such target '//sub:missing': target 'missing' not declared in package 'sub' defined by /w/sub/BUILD.bazel\n\
            /w/BUILD.bazel:13:8: no such target '//sub:missing': target 'missing' not declared in package 'sub' defined by /w/sub/BUILD.bazel and referenced by '//:dep'";
        let repository = "no such package '@@[unknown repo 'emojis' requested from @@]//file': The repository '@@[unknown repo 'emojis' requested from @@]' could not be resolved: No repository visible as '@emojis' from main repository\n\
            /w/BUILD.bazel:2:8: no such package '@@[unknown repo 'emojis' requested from @@]//file': The repository '@@[unknown repo 'emojis' requested from @@]' could not be resolved: No repository visible as '@emojis' from main repository and referenced by '//:unknown_repo'";
        let package = "no such package 'nopkg': BUILD file not found in any of the following directories. Add a BUILD file to a directory to mark it as a package.\n - nopkg\n\
            /w/BUILD.bazel:55:8: no such package 'nopkg': BUILD file not found in any of the following directories. Add a BUILD file to a directory to mark it as a package.\n - nopkg and referenced by '//:missing_pkg'";
        let broken = "/w/BUILD.bazel:71:8: Target '//broken:x' contains an error and its package is in error and referenced by '//:broken_pkg'";
        let implicit = "/w/BUILD.bazel:3:8: every rule of type r implicitly depends upon the target '//t:gone', but this target could not be found because of: no such target '//t:gone': target 'gone' not declared in package 't'";
        let implicit_package = "/w/BUILD.bazel:3:8: every rule of type r implicitly depends upon the target '//nopkg:x', but this target could not be found because of: no such package 'nopkg': BUILD file not found";
        let fetch = "/w/BUILD.bazel:3:8: //:x depends on @@r+//:f in repository @@r+ which failed to fetch. no such package '@@r+//': boom";
        for (error, loading) in [
            (target, true),
            (broken, true),
            (implicit, true),
            (fetch, true),
            (repository, false),
            (package, false),
            (implicit_package, false),
        ] {
            assert_eq!(loading_root_cause(error), loading, "{error}");
        }
        assert!(missing_edge(target) && missing_edge(repository) && missing_edge(package));
        assert_eq!(
            analysis_failure_detail(
                repository,
                Some("Analysis of target '//:unknown_repo' failed; build aborted: Analysis failed")
            ),
            "Analysis of target '//:unknown_repo' failed; build aborted: The repository '@@[unknown repo 'emojis' requested from @@]' could not be resolved: No repository visible as '@emojis' from main repository"
        );
        assert_eq!(
            analysis_failure_detail(
                target,
                Some("Analysis of target '//:dep' failed; build aborted: Analysis failed")
            ),
            "Analysis of target '//:dep' failed; build aborted: no such target '//sub:missing': target 'missing' not declared in package 'sub' defined by /w/sub/BUILD.bazel"
        );
    }

    #[test]
    fn events_split_at_located_lines() {
        assert_eq!(events(VISIBILITY), vec![VISIBILITY]);
        let missing = "/w/sub/BUILD.bazel: no such target '//sub:missing': target 'missing' not declared in package 'sub' defined by /w/sub/BUILD.bazel\n\
            /w/BUILD.bazel:13:8: no such target '//sub:missing': target 'missing' not declared in package 'sub' defined by /w/sub/BUILD.bazel and referenced by '//:dep'";
        let split = events(missing);
        assert_eq!(split.len(), 2);
        assert!(split[0].starts_with("/w/sub/BUILD.bazel: no such target"));
        assert!(split[1].starts_with("/w/BUILD.bazel:13:8: no such target"));
        assert!(missing_edge(missing));
        // A traceback's frames and a cycle's lines continue their event.
        let traceback = "/w/BUILD.bazel:36:13: in r rule //:x: \nTraceback (most recent call last):\n\tFile \"/w/defs.bzl\", line 30, column 9, in _impl\n\t\tfail(\"x\")\nError in fail: x";
        assert_eq!(events(traceback), vec![traceback]);
        assert_eq!(
            events("no such package 'x': gone\n - x"),
            vec!["no such package 'x': gone\n - x"]
        );
        // A path that is no build file starts no event.
        assert_eq!(events("a\n/w/out.txt: b").len(), 1);
        // The last event keeps the trailing newlines, printed without one.
        let select = "/w/BUILD:1:2: configurable attribute \"cmd\" in //:x doesn't match.\n\n";
        assert_eq!(events(select), vec![select]);
        assert_eq!(
            printed(select),
            "/w/BUILD:1:2: configurable attribute \"cmd\" in //:x doesn't match.\n"
        );
        assert_eq!(failing_target(select), Some("//:x"));
        assert_eq!(
            events("a\n\n/w/BUILD:1:2: b"),
            vec!["a\n", "/w/BUILD:1:2: b"]
        );
    }

    #[test]
    fn loading_messages_split_only_after_events() {
        // A BUILD file's syntax errors, then the pattern's own messages
        // (B107): each its own event.
        let wildcard = "/w/p/BUILD:4:5: syntax error at 'outs': expected ,\n\
            package contains errors: p\n\
            package contains errors: p: syntax error at 'outs': expected ,\n\
            Error evaluating '//p/...': error loading package 'p': Package 'p' contains errors";
        assert_eq!(events(wildcard).len(), 4);
        let target = "/w/p/BUILD:4:5: syntax error at 'outs': expected ,\n\
            no such target '//p:x': target 'x' not declared in package 'p' defined by /w/p/BUILD";
        assert_eq!(events(target).len(), 2);
        // A fail() message's lines are the message's (oracle review: the
        // text after the traceback's `error: fail: boom` is the user's).
        let fail = "Traceback (most recent call last):\n  \
            * /w/p/BUILD:2, in <module>\n      \
            fail(\"boom\\nno such target '//q:y': whatever\")\n\
            error: fail: boom\n\
            no such target '//q:y': whatever\n \
            --> /w/p/BUILD:2:1";
        assert_eq!(events(fail), vec![fail]);
        assert_eq!(
            events("error: x\nerror loading package 'p': y\nno such target '//p:x': z"),
            vec!["error: x\nerror loading package 'p': y\nno such target '//p:x': z"]
        );
        // A loading message first anchors the next one.
        assert_eq!(
            events("error loading package 'p': y\nno such target '//p:x': z").len(),
            2
        );
    }

    #[test]
    fn failing_targets_and_abort_messages() {
        assert_eq!(failing_target(VISIBILITY), Some("//:invisible"));
        assert_eq!(
            failing_target(
                "/w/BUILD:22:9: in deps attribute of dep_rule rule //:d: rule '//:missing' does not exist"
            ),
            Some("//:d")
        );
        assert_eq!(
            failing_target(
                "/w/BUILD:79:16: While resolving toolchains for target //:t (1ea9503): No matching toolchains"
            ),
            Some("//:t")
        );
        assert_eq!(
            failing_target("analysis of //:impl: Traceback (most recent call last):"),
            Some("//:impl")
        );
        let requested = vec!["//:invisible".to_owned()];
        assert_eq!(
            analysis_aborted(VISIBILITY, &requested).as_deref(),
            Some("Analysis of target '//:invisible' failed; build aborted")
        );
        // A dependency's own error.
        let impl_fail = "/w/BUILD.bazel:36:13: in failing_rule rule //:impl_fail: \nTraceback";
        assert_eq!(
            analysis_aborted(impl_fail, &["//:impl_fail_test".to_owned()]).as_deref(),
            Some("Analysis of target '//:impl_fail_test' failed; build aborted: Analysis failed")
        );
        let cycle_error = "/w/BUILD.bazel:62:8: in genrule rule //:a: cycle in dependency graph:\n.-> //:a (1)\n|   //:b (1)\n`-- //:a (1)";
        assert_eq!(
            analysis_aborted(cycle_error, &["//:a".to_owned()]).as_deref(),
            Some("Analysis of target '//:a' failed; build aborted")
        );
        assert_eq!(
            analysis_aborted(
                "Analysis of target '//:i' failed; build aborted: Target //:i is incompatible",
                &["//:i".to_owned()]
            ),
            None
        );
        // A select() key's failure: the requested target's own error.
        let keys = "/w/c/BUILD:8:15: in flag_values attribute of config_setting rule //c:m: rule '//c:x' does not exist\n\
            /w/c/BUILD:8:15: Analysis of target '//c:m' (config: 1ea9503) failed\n\
            /w/c/BUILD:16:6: errors encountered resolving select() keys for //c:use";
        assert_eq!(
            analysis_aborted(keys, &["//c:use".to_owned()]).as_deref(),
            Some("Analysis of target '//c:use' failed; build aborted")
        );
        assert_eq!(
            analysis_failure_detail(
                keys,
                Some("Analysis of target '//c:use' failed; build aborted")
            ),
            "Analysis of target '//c:use' failed; build aborted: errors encountered resolving select() keys for //c:use"
        );
        assert!(names_a_target(keys));
        assert!(!names_a_target(
            "/w/e/BUILD:7:9: in constraint_values attribute of platform rule //e:dup: Duplicate\n\
             Target //e:dup was referenced as a platform, but does not provide PlatformInfo"
        ));
        assert!(!names_a_target(
            "com.google.devtools.build.lib.packages.NoSuchTargetException: no such target '//:p'"
        ));
        // A rule error gets its ConfiguredValueCreationException, once.
        let with = with_configured_failure(
            VISIBILITY.to_owned(),
            "//:invisible",
            Some("/w/BUILD.bazel:28:8"),
            "1ea9503",
        );
        assert!(with.ends_with(
            "\n/w/BUILD.bazel:28:8: Analysis of target '//:invisible' (config: 1ea9503) failed"
        ));
        assert_eq!(events(&with).len(), 2);
        assert_eq!(
            with_configured_failure(
                with.clone(),
                "//:invisible",
                Some("/w/BUILD.bazel:28:8"),
                "1ea9503"
            ),
            with
        );
        // Another target's error, a cycle: unchanged.
        assert_eq!(
            with_configured_failure(VISIBILITY.to_owned(), "//:other", None, "1ea9503"),
            VISIBILITY
        );
        assert_eq!(
            with_configured_failure(cycle_error.to_owned(), "//:a", None, "1ea9503"),
            cycle_error
        );
        assert_eq!(
            analysis_failure_detail(
                &with,
                Some("Analysis of target '//:invisible' failed; build aborted")
            ),
            "Analysis of target '//:invisible' failed; build aborted: Analysis of target '//:invisible' (config: 1ea9503) failed"
        );
        // `//:a` is not mentioned by `//:ab`.
        assert!(!mentions("rule //:ab: x", "//:a"));
        assert!(mentions("rule //:a: x", "//:a"));
        // A dependency's rule error: the cause is its first event.
        assert_eq!(
            analysis_failure_detail(
                &with,
                Some("Analysis of target '//:uses' failed; build aborted: Analysis failed")
            ),
            "Analysis of target '//:uses' failed; build aborted: in genrule rule //:invisible: Visibility error:\n\
             target '//sub:private' is not visible from\ntarget '//:invisible'\n\
             Recommendation: modify the visibility declaration"
        );
    }

    #[test]
    fn native_reports_are_native_words_not_rule_text() {
        assert!(native_report(
            "/w/BUILD.bazel:3:1: Starlark transition on '//command_line_option:objccopt' is not implemented in the native profile (modelled native options: …)"
        ));
        assert!(native_report("unsupported option --foo"));
        assert!(native_report(
            "internal error: BAZEL_RS_ANALYSIS=eval: a root with another value"
        ));
        assert!(native_report(
            "/w/BUILD:1:1: a\n/w/b/BUILD:2:2: host preparation node limit exceeded (100)"
        ));
        // A rule's or macro's fail() text sits below a traceback's first line.
        let traceback = "analysis of //:x: Traceback (most recent call last):\n  * //:defs.bzl:3, in _impl\n      fail(\"rate limit exceeded\")\nerror: fail: rate limit exceeded";
        assert!(!native_report(traceback));
        assert!(!native_report(
            "/w/BUILD.bazel:36:13: in r rule //:x: \nTraceback (most recent call last):\n\tFile \"/w/defs.bzl\", line 3\nError in fail: internal error"
        ));
        // A cycle is native's own line, not a message containing the words.
        assert!(cycle(
            "/w/BUILD:1:1: in genrule rule //:a: cycle in dependency graph:\n.-> //:a (1)\n`-- //:a (1)"
        ));
        assert!(!cycle(
            "analysis of //:x: Traceback\nerror: fail: cycle in dependency graph: here"
        ));
        // Only native's own platform sentence names no target.
        assert!(names_a_target(
            "/w/BUILD:1:1: in r rule //:x: \nTraceback\nError in fail: this was referenced as a platform, but does not provide PlatformInfo"
        ));
    }
}
