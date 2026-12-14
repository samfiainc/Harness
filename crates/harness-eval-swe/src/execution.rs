use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::EvalError;

const DEFAULT_TIMEOUT_SECS: u64 = 3_600;

/// An executable and argument vector. No shell is implied.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandDescriptor {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl CommandDescriptor {
    #[must_use]
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        validate_text(&self.program, "command program")?;
        for argument in &self.args {
            validate_no_nul(argument, "command argument")?;
        }
        validate_environment(&self.env)?;
        if let Some(cwd) = &self.cwd {
            validate_path_text(cwd, "command cwd")?;
        }
        if self.timeout_secs == 0 {
            return Err(invalid("command timeout_secs must be greater than zero"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    None,
    Bridge,
    Host,
}

impl NetworkMode {
    fn as_docker_name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bridge => "bridge",
            Self::Host => "host",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountDescriptor {
    pub host: PathBuf,
    pub container: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// A deterministic Docker invocation for one evaluation command.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerDescriptor {
    pub image: String,
    #[serde(default)]
    pub network: NetworkMode,
    #[serde(default)]
    pub read_only_rootfs: bool,
    #[serde(default)]
    pub mounts: Vec<MountDescriptor>,
    pub command: CommandDescriptor,
}

impl ContainerDescriptor {
    pub fn validate(&self) -> Result<(), EvalError> {
        if self.image.trim().is_empty()
            || self.image.starts_with('-')
            || self.image.chars().any(char::is_whitespace)
            || self.image.contains('\0')
        {
            return Err(invalid(
                "container image must be nonblank, contain no whitespace, and not start with '-'",
            ));
        }
        self.command.validate()?;
        if let Some(cwd) = &self.command.cwd {
            validate_container_path(cwd, "container command cwd")?;
        }

        let mut targets = BTreeMap::new();
        for mount in &self.mounts {
            validate_host_path(&mount.host, "mount host path")?;
            validate_container_path(&mount.container, "mount container path")?;
            // Docker's --mount value uses commas as separators. Reject rather
            // than silently constructing an ambiguous invocation.
            for (path, field) in [(&mount.host, "host"), (&mount.container, "container")] {
                let text = path.to_str().ok_or_else(|| invalid("mount paths must be UTF-8"))?;
                if text.contains(',') {
                    return Err(invalid(format!("mount {field} path must not contain a comma")));
                }
            }
            if targets.insert(&mount.container, &mount.host).is_some() {
                return Err(invalid(format!(
                    "duplicate container mount target {}",
                    mount.container.display()
                )));
            }
        }
        Ok(())
    }

    /// Convert this descriptor to a direct `docker run` argv descriptor.
    /// Environment ordering is stable and no shell quoting is required.
    pub fn to_docker_command(&self, container_name: &str) -> Result<CommandDescriptor, EvalError> {
        self.validate()?;
        let mut name_bytes = container_name.bytes();
        let valid_name = name_bytes.next().is_some_and(|byte| byte.is_ascii_alphanumeric())
            && name_bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte));
        if !valid_name {
            return Err(invalid(
                "container name must start with an alphanumeric and contain only alphanumerics, '_', '.', or '-'",
            ));
        }

        let mut args = vec![
            "run".into(),
            "--rm".into(),
            "--name".into(),
            container_name.into(),
            "--network".into(),
            self.network.as_docker_name().into(),
        ];
        if self.read_only_rootfs {
            args.push("--read-only".into());
        }
        for mount in &self.mounts {
            let mut value = format!(
                "type=bind,source={},target={}",
                mount.host.display(),
                mount.container.display()
            );
            if mount.read_only {
                value.push_str(",readonly");
            }
            args.extend(["--mount".into(), value]);
        }
        for (key, value) in &self.command.env {
            args.extend(["--env".into(), format!("{key}={value}")]);
        }
        if let Some(cwd) = &self.command.cwd {
            args.extend(["--workdir".into(), cwd.display().to_string()]);
        }
        args.push(self.image.clone());
        args.push(self.command.program.clone());
        args.extend(self.command.args.clone());

        Ok(CommandDescriptor {
            program: "docker".into(),
            args,
            env: BTreeMap::new(),
            cwd: None,
            timeout_secs: self.command.timeout_secs,
        })
    }
}

const fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn validate_environment(env: &BTreeMap<String, String>) -> Result<(), EvalError> {
    for (key, value) in env {
        if key.is_empty() || key.contains(['=', '\0']) {
            return Err(invalid(format!("invalid environment variable name {key:?}")));
        }
        validate_no_nul(value, "environment variable value")?;
    }
    Ok(())
}

/// A path on the machine running the evaluation, judged by that machine's
/// rules (so `C:\\tasks` is absolute on Windows and `/tasks` is not).
fn validate_host_path(path: &Path, field: &str) -> Result<(), EvalError> {
    validate_path_text(path, field)?;
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(invalid(format!("{field} must be an absolute, normalized path")));
    }
    Ok(())
}

/// A path inside the container. Containers are always POSIX, so this is
/// judged as a POSIX path no matter which operating system hosts the run.
fn validate_container_path(path: &Path, field: &str) -> Result<(), EvalError> {
    validate_path_text(path, field)?;
    let text = path.to_str().ok_or_else(|| invalid(format!("{field} must be UTF-8")))?;
    let normalized = text.starts_with('/')
        && !text.contains('\\')
        && (text == "/" || text[1..].split('/').all(|segment| !matches!(segment, "" | "." | "..")));
    if !normalized {
        return Err(invalid(format!("{field} must be an absolute, normalized POSIX path")));
    }
    Ok(())
}

fn validate_path_text(path: &Path, field: &str) -> Result<(), EvalError> {
    let text = path.to_str().ok_or_else(|| invalid(format!("{field} must be UTF-8")))?;
    if text.is_empty() {
        return Err(invalid(format!("{field} must not be empty")));
    }
    validate_no_nul(text, field)
}

fn validate_text(value: &str, field: &str) -> Result<(), EvalError> {
    if value.trim().is_empty() {
        return Err(invalid(format!("{field} must not be blank")));
    }
    validate_no_nul(value, field)
}

fn validate_no_nul(value: &str, field: &str) -> Result<(), EvalError> {
    if value.contains('\0') {
        Err(invalid(format!("{field} must not contain NUL")))
    } else {
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> EvalError {
    EvalError::InvalidExecution(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute host directory in the host platform's own syntax.
    #[cfg(windows)]
    const HOST_TASK_DIR: &str = r"C:\tmp\task";
    #[cfg(not(windows))]
    const HOST_TASK_DIR: &str = "/tmp/task";

    fn container() -> ContainerDescriptor {
        let mut command = CommandDescriptor::new("pytest");
        command.args = vec!["-q".into(), "tests/test_example.py".into()];
        command.cwd = Some("/workspace".into());
        command.env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
        ContainerDescriptor {
            image: "example/swe@sha256:abcdef".into(),
            network: NetworkMode::None,
            read_only_rootfs: true,
            mounts: vec![MountDescriptor {
                host: HOST_TASK_DIR.into(),
                container: "/workspace".into(),
                read_only: false,
            }],
            command,
        }
    }

    #[test]
    fn builds_direct_deterministic_docker_argv() {
        let docker = container().to_docker_command("swe-attempt-1").unwrap();
        let mount = format!("type=bind,source={HOST_TASK_DIR},target=/workspace");
        assert_eq!(docker.program, "docker");
        assert_eq!(
            docker.args,
            [
                "run",
                "--rm",
                "--name",
                "swe-attempt-1",
                "--network",
                "none",
                "--read-only",
                "--mount",
                mount.as_str(),
                "--env",
                "PYTHONDONTWRITEBYTECODE=1",
                "--workdir",
                "/workspace",
                "example/swe@sha256:abcdef",
                "pytest",
                "-q",
                "tests/test_example.py"
            ]
        );
        assert!(docker.env.is_empty());
    }

    #[test]
    fn rejects_ambiguous_mounts_and_shell_nuls() {
        let mut descriptor = container();
        descriptor.mounts.push(descriptor.mounts[0].clone());
        assert!(descriptor.validate().unwrap_err().to_string().contains("duplicate"));

        let mut descriptor = container();
        descriptor.command.args.push("bad\0arg".into());
        assert!(descriptor.validate().is_err());

        let mut descriptor = container();
        descriptor.command.cwd = Some("/workspace/../outside".into());
        assert!(descriptor.validate().is_err());
    }

    #[test]
    fn container_paths_are_posix_on_every_host() {
        for valid in ["/", "/workspace", "/a/b.c/d-e"] {
            assert!(validate_container_path(Path::new(valid), "path").is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "workspace",
            "./workspace",
            "/a/../b",
            "/a/./b",
            "/a//b",
            "/a/",
            r"C:\workspace",
            r"/a\b",
        ] {
            assert!(validate_container_path(Path::new(invalid), "path").is_err(), "{invalid}");
        }
    }

    #[test]
    fn host_paths_follow_the_host_platform() {
        assert!(validate_host_path(Path::new(HOST_TASK_DIR), "path").is_ok());
        assert!(validate_host_path(Path::new("relative/dir"), "path").is_err());
        let escaping = Path::new(HOST_TASK_DIR).join("..").join("other");
        assert!(validate_host_path(&escaping, "path").is_err());
    }

    #[test]
    fn rejects_zero_timeouts_and_invalid_container_names() {
        let mut descriptor = container();
        descriptor.command.timeout_secs = 0;
        assert!(descriptor.validate().is_err());
        assert!(container().to_docker_command("../bad").is_err());
    }

    #[test]
    fn image_cannot_be_reinterpreted_as_a_docker_option() {
        let mut descriptor = container();
        descriptor.image = "--privileged".into();
        assert!(descriptor.to_docker_command("swe-attempt-1").is_err());
    }
}
