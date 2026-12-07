//! Action-boundary conversion of BUILD/analysis-model strings.
//!
//! Bazel 9.3 keeps strings as raw bytes (Latin-1 Java chars). A BUILD/.bzl
//! literal with byte escapes that do not form UTF-8 (`'\377'`) therefore holds
//! a lone byte, which the vendored interpreter represents as the private-use
//! character U+10FF00 + byte (`starlark::eval::bazel_byte_char`). Bazel turns
//! internal strings into process arguments and environment values with
//! `StringEncoding.internalToPlatform` (lib/util/StringEncoding.java:105-110:
//! a UTF-8 decoding with U+FFFD replacement when `sun.jnu.encoding` is not
//! ISO-8859-1), and `FileWriteAction` writes the internal bytes unchanged
//! (analysis/actions/FileWriteAction.java:272). Input and output paths keep
//! the internal bytes (`internal_path`).

use std::borrow::Cow;
use std::path::{Path, PathBuf};

fn byte_of(c: char) -> Option<u8> {
    let value = u32::from(c);
    (0x10_ff00..=0x10_ffff)
        .contains(&value)
        .then(|| (value - 0x10_ff00) as u8)
}

/// The internal (Bazel) bytes of a native string.
pub fn internal_bytes(text: &str) -> Cow<'_, [u8]> {
    if !text.chars().any(|c| byte_of(c).is_some()) {
        return Cow::Borrowed(text.as_bytes());
    }
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        match byte_of(c) {
            Some(byte) => out.push(byte),
            None => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    Cow::Owned(out)
}

/// `StringEncoding.internalToPlatform` with a UTF-8 platform encoding.
pub fn platform(text: &str) -> Cow<'_, str> {
    match internal_bytes(text) {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(bytes) => Cow::Owned(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

/// A file path holding the internal bytes of its string: Bazel's file system
/// passes a path's Latin-1 chars to the kernel as the bytes themselves (unix
/// JNI), so a target name with a lone `\377` names the byte 0xFF, not the
/// UTF-8 of the native stand-in U+10FFFF.
pub fn internal_path(path: &Path) -> Cow<'_, Path> {
    use std::os::unix::ffi::OsStringExt;
    match path.to_str().map(internal_bytes) {
        Some(Cow::Owned(bytes)) => Cow::Owned(PathBuf::from(std::ffi::OsString::from_vec(bytes))),
        _ => Cow::Borrowed(path),
    }
}

/// Whether a native string holds a lone (non-UTF-8) Bazel byte.
pub fn has_lone_bytes(text: &str) -> bool {
    text.chars().any(|c| byte_of(c).is_some())
}

/// The action as Bazel spawns it: program, command, arguments and environment
/// converted with [`platform`], input and output paths with [`internal_path`].
/// Borrowed when nothing changes.
pub fn platform_action(action: &crate::action::Action) -> Cow<'_, crate::action::Action> {
    let changes = |text: &str| matches!(platform(text), Cow::Owned(_));
    let path_changes = |path: &Path| matches!(internal_path(path), Cow::Owned(_));
    let java_changes = action.extra.java_compile.as_ref().is_some_and(|java| {
        java.flags.iter().any(|flag| changes(flag))
            || java
                .classpath
                .iter()
                .chain(&java.direct_jars)
                .chain(&java.dependency_jdeps)
                .chain(&java.mandatory_inputs)
                .chain(java.output_jdeps.iter())
                .any(|path| path_changes(path))
    });
    if !java_changes
        && !changes(&action.command)
        && !action
            .inputs
            .iter()
            .any(|(source, destination)| path_changes(source) || path_changes(destination))
        && !action.outputs.iter().any(|output| path_changes(output))
        && !action.program.as_deref().is_some_and(changes)
        && !action.arguments.iter().any(|argument| changes(argument))
        && !action
            .environment
            .iter()
            .any(|(key, value)| changes(key) || changes(value))
    {
        return Cow::Borrowed(action);
    }
    let mut converted = action.clone();
    converted.command = platform(&action.command).into_owned();
    converted.inputs = action
        .inputs
        .iter()
        .map(|(source, destination)| {
            (
                internal_path(source).into_owned().into(),
                internal_path(destination).into_owned().into(),
            )
        })
        .collect();
    converted.outputs = action
        .outputs
        .iter()
        .map(|output| internal_path(output).into_owned())
        .collect();
    converted.program = action
        .program
        .as_deref()
        .map(|program| platform(program).into_owned());
    converted.arguments = action
        .arguments
        .iter()
        .map(|argument| crate::interner::IStr::new(&platform(argument)))
        .collect();
    converted.environment = action
        .environment
        .iter()
        .map(|(key, value)| (platform(key).into_owned(), platform(value).into_owned()))
        .collect();
    if let Some(java) = &mut converted.extra.java_compile {
        java.flags
            .iter_mut()
            .for_each(|flag| *flag = platform(flag).into_owned());
        for path in java
            .classpath
            .iter_mut()
            .chain(&mut java.direct_jars)
            .chain(&mut java.dependency_jdeps)
            .chain(&mut java.mandatory_inputs)
            .chain(java.output_jdeps.iter_mut())
        {
            *path = internal_path(path).into_owned();
        }
    }
    Cow::Owned(converted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_bytes_map_back_and_decode_with_replacement() {
        let ff = starlark::eval::bazel_byte_char(0xff);
        let c3 = starlark::eval::bazel_byte_char(0xc3);
        let a9 = starlark::eval::bazel_byte_char(0xa9);
        assert_eq!(internal_bytes(&format!("A{ff}")).as_ref(), b"A\xff");
        assert_eq!(platform(&format!("A{ff}")), "A\u{fffd}");
        // Bytes that only form UTF-8 together decode like Bazel's boundary.
        assert_eq!(platform(&format!("{c3}{a9}")), "é");
        assert!(matches!(platform("plain é"), Cow::Borrowed("plain é")));
        assert!(matches!(internal_bytes("plain"), Cow::Borrowed(b"plain")));
    }

    #[test]
    fn actions_are_converted_only_when_they_carry_lone_bytes() {
        let ff = starlark::eval::bazel_byte_char(0xff);
        let action = crate::action::Action {
            id: "a".into(),
            command: "echo ok".into(),
            inputs: Vec::new().into(),
            outputs: Vec::new(),
            write: None,
            program: None,
            arguments: vec!["x".into()],
            environment: [("K".to_owned(), "v".to_owned())].into(),
            shell_strict: true,
            ..Default::default()
        };
        assert!(matches!(platform_action(&action), Cow::Borrowed(_)));
        let mut bytes = action.clone();
        bytes.command = format!("printf {ff}");
        bytes.arguments = vec![format!("a{ff}").into()];
        bytes.environment = [(format!("K{ff}"), format!("v{ff}"))].into();
        bytes.outputs = vec![PathBuf::from(format!("bazel-out/bin/{ff}.txt"))];
        bytes.inputs = vec![(
            (PathBuf::from(format!("p/{ff}"))).into(),
            PathBuf::from("p/x").into(),
        )]
        .into();
        let converted = platform_action(&bytes);
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(
            converted.outputs[0].as_os_str().as_bytes(),
            b"bazel-out/bin/\xff.txt"
        );
        assert_eq!(converted.inputs[0].0.as_os_str().as_bytes(), b"p/\xff");
        assert_eq!(converted.inputs[0].1, PathBuf::from("p/x"));
        assert_eq!(converted.command, "printf \u{fffd}");
        assert_eq!(converted.arguments, ["a\u{fffd}"]);
        assert_eq!(converted.environment["K\u{fffd}"], "v\u{fffd}");
    }
}
