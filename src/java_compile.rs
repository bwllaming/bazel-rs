//! Semantic JavaBuilder intent, retained in binary action plans. Attempt state
//! (decoded jdeps, reduced classpath, fallback outcome) is invocation-local.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::action::Action;
use crate::command_line::{CommandLineSpec, Group, ParamFileInfo, ParamFileType, Part};

/// JavaConfiguration.JavaClasspathMode of one compilation
/// (`--experimental_java_classpath`, OFF when JavaCompileActionBuilder.build
/// turns reduction off).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ClasspathMode {
    Off,
    Bazel,
    /// JavaBuilder reduces the classpath itself from `--deps_artifacts`
    /// (one full spawn).
    Javabuilder,
    /// A reduced spawn without the fallback (`--reduce_classpath_mode NONE`).
    BazelNoFallback,
}

impl ClasspathMode {
    /// The option's constant name (`OFF`, `JAVABUILDER`, `BAZEL`,
    /// `BAZEL_NO_FALLBACK`).
    pub(crate) fn of_option(name: &str) -> Self {
        match name {
            "OFF" => Self::Off,
            "JAVABUILDER" => Self::Javabuilder,
            "BAZEL_NO_FALLBACK" => Self::BazelNoFallback,
            _ => Self::Bazel,
        }
    }

    /// Bazel reduces the classpath from the dependencies' jdeps
    /// (JavaCompileAction.execute's reduced spawn).
    pub(crate) fn reduces(self) -> bool {
        matches!(self, Self::Bazel | Self::BazelNoFallback)
    }

    /// The enum's ordinal (JavaCompileAction.computeKey).
    pub(crate) fn ordinal(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Javabuilder => 1,
            Self::Bazel => 2,
            Self::BazelNoFallback => 3,
        }
    }

    /// The full spawn's classpath flags after `--classpath`
    /// (JavaCompileAction.getFullClasspathLine).
    pub(crate) fn full_classpath_flags(self, dependency_jdeps: &[String]) -> Vec<String> {
        let mut flags = Vec::new();
        if self == Self::Javabuilder {
            flags.extend([
                "--reduce_classpath_mode".to_owned(),
                "JAVABUILDER_REDUCED".to_owned(),
            ]);
            if !dependency_jdeps.is_empty() {
                flags.push("--deps_artifacts".to_owned());
                flags.extend(dependency_jdeps.iter().cloned());
            }
        }
        flags
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JavaCompileSpec {
    pub mode: ClasspathMode,
    /// Literal compiler flags, excluding the separate classpath part.
    pub flags: Vec<String>,
    #[serde(with = "crate::snapshot::codec::paths")]
    pub classpath: Vec<PathBuf>,
    #[serde(with = "crate::snapshot::codec::paths")]
    pub direct_jars: Vec<PathBuf>,
    #[serde(with = "crate::snapshot::codec::paths")]
    pub dependency_jdeps: Vec<PathBuf>,
    /// Explicit membership: a classpath jar may also be an additional/tool
    /// input and must then be staged even when reduction does not select it.
    #[serde(with = "crate::snapshot::codec::paths")]
    pub mandatory_inputs: Vec<PathBuf>,
    #[serde(with = "crate::snapshot::codec::optional_path")]
    pub output_jdeps: Option<PathBuf>,
}

impl JavaCompileSpec {
    pub(crate) fn validate(&self, action: &Action) -> Result<(), String> {
        if action.program.is_none()
            || action.write.is_some()
            || action.extra.transform.is_some()
            || !action.extra.tree_outputs.is_empty()
            || !action.extra.symlink_outputs.is_empty()
            || !action.extra.param_files.is_empty()
        {
            return Err("Java compilation requires a direct spawn with regular outputs and policy-owned parameter files".into());
        }
        if self.mode.reduces() && self.output_jdeps.is_none() {
            return Err("BAZEL Java compilation requires an output jdeps artifact".into());
        }
        if let Some(output) = &self.output_jdeps
            && !action.outputs.contains(output)
        {
            return Err("Java output jdeps is not a declared action output".into());
        }
        let inputs: HashSet<&Path> = action
            .inputs
            .iter()
            .map(|(_, dest)| dest.as_path())
            .collect();
        for path in self
            .classpath
            .iter()
            .chain(&self.direct_jars)
            .chain(&self.dependency_jdeps)
            .chain(&self.mandatory_inputs)
        {
            crate::action::validate_relative(path)?;
            if path.to_str().is_none() {
                return Err(
                    "Java compiler artifact paths containing non-UTF-8 bytes are not supported"
                        .into(),
                );
            }
        }
        for path in self
            .classpath
            .iter()
            .chain(&self.dependency_jdeps)
            .chain(&self.mandatory_inputs)
        {
            if !inputs.contains(path.as_path()) {
                return Err(format!(
                    "Java compilation policy input '{}' is not declared",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// JavaCompileAction.getReducedClasspath: direct jars plus ALL dependency
    /// paths, used as membership to filter the full classpath in its own order.
    pub(crate) fn reduced_classpath(
        &self,
        mut read: impl FnMut(&Path) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<PathBuf>, String> {
        if !self.mode.reduces() {
            return Ok(self.classpath.clone());
        }
        let potential: HashSet<&Path> = self.classpath.iter().map(PathBuf::as_path).collect();
        let mut selected: HashSet<&Path> = self.direct_jars.iter().map(PathBuf::as_path).collect();
        // Bound the metadata handled by one compilation; no global memo.
        let mut remaining = 64 * 1024 * 1024usize;
        for dependency in &self.dependency_jdeps {
            let bytes = read(dependency)?;
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or("Java dependency metadata exceeds 64 MiB per compilation")?;
            let deps = crate::java_deps::parse(&bytes)
                .map_err(|error| format!("{}: {error}", dependency.display()))?;
            for dependency in deps.paths {
                if let Some(path) = potential.get(Path::new(dependency)) {
                    selected.insert(*path);
                }
            }
        }
        Ok(self
            .classpath
            .iter()
            .filter(|path| selected.contains(path.as_path()))
            .cloned()
            .collect())
    }

    /// One attempt's spawn: the reduced or the full classpath; under path
    /// mapping (`mapping`: the action's, crate::path_mapping) the command
    /// lines expanded with the StrippingPathMapper (the mapped flags and
    /// executable, the classpath and `--deps_artifacts` artifacts mapped,
    /// the parameter files at their mapped paths), the inputs staged at and
    /// the outputs produced at their mapped paths (JavaCompileAction
    /// .getReducedSpawn/getFullSpawn with PathMappers.create).
    pub(crate) fn attempt(
        &self,
        logical: &Action,
        reduced: &[PathBuf],
        fallback: bool,
        mapping: Option<&crate::action::PathMapping>,
    ) -> Result<Action, String> {
        let path = |path: &PathBuf| {
            let text = path.to_string_lossy();
            match mapping {
                Some(_) => crate::path_mapping::strip(&text).into_owned(),
                None => text.into_owned(),
            }
        };
        let classpath = if fallback { &self.classpath } else { reduced };
        let mut cp = Vec::new();
        if !classpath.is_empty() {
            cp.push("--classpath".to_owned());
            cp.extend(classpath.iter().map(path));
        }
        match self.mode {
            ClasspathMode::Bazel => cp.extend([
                "--reduce_classpath_mode".to_owned(),
                if fallback {
                    "BAZEL_FALLBACK"
                } else {
                    "BAZEL_REDUCED"
                }
                .to_owned(),
            ]),
            ClasspathMode::BazelNoFallback => {
                cp.extend(["--reduce_classpath_mode".to_owned(), "NONE".to_owned()]);
            }
            mode => {
                cp.extend(mode.full_classpath_flags(
                    &self.dependency_jdeps.iter().map(path).collect::<Vec<_>>(),
                ))
            }
        }
        let part = |args| Part {
            groups: vec![Group::Strings(args)],
            flag_per_line: false,
            param: Some(ParamFileInfo {
                flag_format: "@%s".into(),
                always: true,
                file_type: ParamFileType::Unquoted,
                flags_only: false,
            }),
        };
        let flags = mapping
            .and_then(|mapping| mapping.java_flags.clone())
            .unwrap_or_else(|| self.flags.clone());
        let executable = match mapping {
            Some(_) => crate::action::mapped_arguments(logical),
            None => crate::action::arguments(logical),
        };
        let spec = CommandLineSpec {
            executable: executable.clone(),
            parts: vec![part(flags), part(cp)],
            primary_output: logical.outputs[0].to_string_lossy().into_owned(),
            max_length: crate::command_line::MIN_PARAM_FILE_SIZE,
        };
        let (arguments, files) = match mapping {
            Some(_) => spec.expand_mapped(None, &executable, false)?,
            None => spec.expand(None)?,
        };
        let mut action = logical.clone();
        if let Some(mapping) = mapping {
            action.program = mapping.program.clone().or_else(|| logical.program.clone());
            if let Some(mapped) = &mapping.arguments {
                action.arguments = mapped.clone();
            }
            action.extra.path_mapping = None;
        }
        action
            .arguments
            .extend(arguments.iter().map(crate::interner::IStr::from));
        action.extra.param_files = files;
        let selected: HashSet<&Path> = self
            .mandatory_inputs
            .iter()
            .chain(classpath)
            .chain(
                self.dependency_jdeps
                    .iter()
                    .filter(|_| !self.mode.reduces()),
            )
            .map(PathBuf::as_path)
            .collect();
        action
            .inputs
            .retain(|(_, dest)| selected.contains(dest.as_path()));
        if mapping.is_some() {
            // Colliding inputs have equal contents (StrippingPathMapper
            // .isPathStrippable): the first is staged.
            let mut seen = HashSet::new();
            action.inputs = std::mem::take(&mut action.inputs)
                .into_vec()
                .into_iter()
                .map(|(source, dest)| {
                    let mapped = crate::path_mapping::strip_path(&dest).into_owned();
                    (source, crate::shared_path::SharedPath::from(mapped))
                })
                .filter(|(_, dest)| seen.insert(dest.clone()))
                .collect();
            action.outputs = action
                .outputs
                .iter()
                .map(|output| crate::path_mapping::strip_path(output).into_owned())
                .collect();
        }
        Ok(action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reduction_preserves_order_and_uses_all_dependency_kinds() {
        let spec = JavaCompileSpec {
            mode: ClasspathMode::Bazel,
            flags: vec![],
            classpath: ["last.jar", "first.jar", "middle.jar"]
                .map(PathBuf::from)
                .to_vec(),
            direct_jars: vec!["first.jar".into()],
            dependency_jdeps: vec!["x.jdeps".into()],
            mandatory_inputs: vec![],
            output_jdeps: Some("out.jdeps".into()),
        };
        let selected = spec
            .reduced_classpath(|_| {
                Ok(b"\x0a\x0c\x0a\x08last.jar\x10\x02\x0a\x0b\x0a\x07unknown\x10\x03".to_vec())
            })
            .unwrap();
        assert_eq!(
            selected,
            [PathBuf::from("last.jar"), PathBuf::from("first.jar")]
        );
        assert!(
            spec.reduced_classpath(|_| Err("missing dependency output".into()))
                .is_err()
        );
        let bytes = postcard::to_stdvec(&spec).unwrap();
        assert_eq!(
            postcard::from_bytes::<JavaCompileSpec>(&bytes).unwrap(),
            spec
        );
    }

    #[test]
    fn mapped_attempts_map_flags_classpath_parameter_files_inputs_and_outputs() {
        let out = "bazel-out/k8-fastbuild/bin/pkg";
        let spec = JavaCompileSpec {
            mode: ClasspathMode::Bazel,
            flags: vec!["--output".into(), format!("{out}/a.jar")],
            classpath: vec![
                format!("{out}/b-hjar.jar").into(),
                "external/r/c.jar".into(),
                "bazel-out/k8-opt/bin/pkg/b-hjar.jar".into(),
            ],
            direct_jars: vec![],
            dependency_jdeps: vec![format!("{out}/b.jdeps").into()],
            mandatory_inputs: vec!["java".into()],
            output_jdeps: Some(format!("{out}/a.jdeps").into()),
        };
        let mut action = Action {
            program: Some("java".into()),
            outputs: vec![
                format!("{out}/a.jar").into(),
                format!("{out}/a.jdeps").into(),
            ],
            ..Default::default()
        };
        for input in ["java", &format!("{out}/b-hjar.jar"), "external/r/c.jar"]
            .into_iter()
            .chain(["bazel-out/k8-opt/bin/pkg/b-hjar.jar"])
        {
            action
                .inputs
                .push((format!("/src/{input}").into(), input.into()));
        }
        let mapping = crate::action::PathMapping {
            java_flags: Some(vec![
                "--output".into(),
                "bazel-out/cfg/bin/pkg/a.jar".into(),
            ]),
            ..Default::default()
        };
        let attempt = spec
            .attempt(&action, &spec.classpath, true, Some(&mapping))
            .unwrap();
        assert_eq!(
            crate::action::arguments(&attempt),
            [
                "java",
                "@bazel-out/cfg/bin/pkg/a.jar-0.params",
                "@bazel-out/cfg/bin/pkg/a.jar-1.params"
            ]
        );
        let files: Vec<(String, String)> = attempt
            .extra
            .param_files
            .iter()
            .map(|(path, bytes)| {
                (
                    path.display().to_string(),
                    String::from_utf8(bytes.clone()).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            files,
            [
                (
                    "bazel-out/cfg/bin/pkg/a.jar-0.params".to_owned(),
                    "--output\nbazel-out/cfg/bin/pkg/a.jar\n".to_owned()
                ),
                (
                    "bazel-out/cfg/bin/pkg/a.jar-1.params".to_owned(),
                    "--classpath\nbazel-out/cfg/bin/pkg/b-hjar.jar\nexternal/r/c.jar\nbazel-out/cfg/bin/pkg/b-hjar.jar\n--reduce_classpath_mode\nBAZEL_FALLBACK\n".to_owned()
                ),
            ]
        );
        // The colliding (equal) inputs are staged once, the first.
        let inputs: Vec<(String, String)> = attempt
            .inputs
            .iter()
            .map(|(source, dest)| (source.display().to_string(), dest.display().to_string()))
            .collect();
        assert_eq!(
            inputs,
            [
                ("/src/java".to_owned(), "java".to_owned()),
                (
                    format!("/src/{out}/b-hjar.jar"),
                    "bazel-out/cfg/bin/pkg/b-hjar.jar".to_owned()
                ),
                (
                    "/src/external/r/c.jar".to_owned(),
                    "external/r/c.jar".to_owned()
                ),
            ]
        );
        assert_eq!(
            attempt.outputs,
            [
                PathBuf::from("bazel-out/cfg/bin/pkg/a.jar"),
                PathBuf::from("bazel-out/cfg/bin/pkg/a.jdeps")
            ]
        );
        assert!(attempt.extra.path_mapping.is_none());
    }

    #[test]
    fn binary_action_roundtrip_retains_raw_intent_but_not_cancellation() {
        use std::os::unix::ffi::OsStringExt;
        let raw = PathBuf::from(std::ffi::OsString::from_vec(b"cp/\xff.jar".to_vec()));
        let spec = JavaCompileSpec {
            mode: ClasspathMode::Bazel,
            flags: vec!["--output".into(), "result.jar".into()],
            classpath: vec![raw.clone()],
            direct_jars: vec![raw],
            dependency_jdeps: vec!["input.jdeps".into()],
            mandatory_inputs: vec!["compiler".into()],
            output_jdeps: Some("result.jdeps".into()),
        };
        let mut action = Action::default();
        action.extra.java_compile = Some(Box::new(spec.clone()));
        action.execution_cancel = Some(crate::interrupt::Interrupt::new());
        let bytes = postcard::to_stdvec(&action).unwrap();
        let decoded: Action = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.extra.java_compile, Some(Box::new(spec)));
        assert!(decoded.execution_cancel.is_none());
    }
}
