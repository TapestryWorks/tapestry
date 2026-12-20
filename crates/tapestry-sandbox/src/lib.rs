//! Optional, fail-closed task sandbox. [Sandbox] owns the permitted filesystem
//! scope; model input cannot select a backend or add paths.
mod process;
mod tools;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tapestry_core::Tool;

/// Whether changes to the permitted workspace are allowed. Network access is
/// disabled in both modes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkspaceAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox is unsupported on this host; no host fallback")]
    Unsupported,
    #[error("invalid sandbox configuration: {0}")]
    Invalid(&'static str),
    #[error("sandbox I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("sandbox timed out after {0} ms")]
    Timeout(u64),
    #[error("sandbox unavailable: {0}")]
    Unavailable(String),
}

/// Task scope supplied by trusted application code. Mount only dedicated
/// task directories, without secrets, nested mounts or privileged services.
/// Writable directories require exclusive ownership of their directory trees for
/// the lifetime of the sandbox and its tools. Keep other processes from modifying
/// those trees or mounting overlapping paths. Directory locks reject a second
/// sandbox writer for the same mount root.
#[derive(Debug, Clone)]
pub struct Sandbox {
    workspace: PathBuf,
    output: Option<PathBuf>,
    access: WorkspaceAccess,
    calls: Arc<tokio::sync::Mutex<()>>,
    _write_locks: Arc<[std::fs::File]>,
    #[cfg(target_os = "macos")]
    runtime: Arc<tempfile::TempDir>,
    #[cfg(target_os = "macos")]
    python: PathBuf,
}

impl Sandbox {
    /// Create a sandbox using the host's supported isolation backend.
    /// Linux uses Bubblewrap; macOS uses Seatbelt via `sandbox-exec`.
    pub async fn new(
        workspace: impl AsRef<Path>,
        output: Option<&Path>,
        access: WorkspaceAccess,
    ) -> Result<Self, SandboxError> {
        #[cfg(target_os = "linux")]
        {
            Self::bubblewrap(workspace, output, access).await
        }
        #[cfg(target_os = "macos")]
        {
            Self::macos(workspace, output, access).await
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (workspace, output, access);
            Err(SandboxError::Unsupported)
        }
    }

    /// Verify that the boundary can actually be installed on this host.
    /// A missing or misconfigured backend is an error, never a fallback.
    pub async fn bubblewrap(
        workspace: impl AsRef<Path>,
        output: Option<&Path>,
        access: WorkspaceAccess,
    ) -> Result<Self, SandboxError> {
        if !cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )) {
            return Err(SandboxError::Unsupported);
        }
        let workspace = task_dir(workspace.as_ref())?;
        let output = output.map(task_dir).transpose()?;
        if output
            .as_ref()
            .is_some_and(|p| p.starts_with(&workspace) || workspace.starts_with(p))
        {
            return Err(SandboxError::Invalid(
                "workspace and output must be disjoint directories",
            ));
        }
        let write_locks = output
            .iter()
            .chain((access == WorkspaceAccess::ReadWrite).then_some(&workspace))
            .map(|path| lock_writable_directory(path))
            .collect::<Result<Vec<_>, _>>()?;
        let sandbox = Self {
            workspace,
            output,
            access,
            calls: Arc::default(),
            _write_locks: write_locks.into(),
            #[cfg(target_os = "macos")]
            runtime: Arc::new(tempfile::tempdir()?),
            #[cfg(target_os = "macos")]
            python: find_python3()?,
        };
        let probe = sandbox
            .run(
                &[
                    "/usr/bin/python3",
                    "-I",
                    "-S",
                    "-c",
                    r#"import errno, os, socket, sys
if bool(os.statvfs('/workspace').f_flag & os.ST_RDONLY) != (sys.argv[1] == 'ro'):
    sys.exit('workspace mount permissions do not match policy')
if os.path.isdir('/output') and os.statvfs('/output').f_flag & os.ST_RDONLY:
    sys.exit('output mount is not writable')
try:
    with socket.socket():
        sys.exit('socket policy was not enforced')
except OSError as error:
    if error.errno != errno.EPERM:
        raise
"#,
                    if access == WorkspaceAccess::ReadOnly {
                        "ro"
                    } else {
                        "rw"
                    },
                ],
                None,
                Duration::from_secs(5),
            )
            .await?;
        if !probe.success {
            return Err(SandboxError::Unavailable(probe.stderr));
        }
        Ok(sandbox)
    }

    /// Verify that the macOS Seatbelt boundary can actually be installed.
    /// The shell runs in the host workspace; `TAPESTRY_OUTPUT` names the
    /// optional output directory because Seatbelt does not provide mount aliases.
    #[cfg(target_os = "macos")]
    pub async fn macos(
        workspace: impl AsRef<Path>,
        output: Option<&Path>,
        access: WorkspaceAccess,
    ) -> Result<Self, SandboxError> {
        if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            return Err(SandboxError::Unsupported);
        }
        let workspace = task_dir(workspace.as_ref())?;
        let output = output.map(task_dir).transpose()?;
        if output
            .as_ref()
            .is_some_and(|p| p.starts_with(&workspace) || workspace.starts_with(p))
        {
            return Err(SandboxError::Invalid(
                "workspace and output must be disjoint directories",
            ));
        }
        let write_locks = output
            .iter()
            .chain((access == WorkspaceAccess::ReadWrite).then_some(&workspace))
            .map(|path| lock_writable_directory(path))
            .collect::<Result<Vec<_>, _>>()?;
        let python = find_python3()?;
        let runtime = Arc::new(tempfile::tempdir()?);
        let sandbox = Self {
            workspace,
            output,
            access,
            calls: Arc::default(),
            _write_locks: write_locks.into(),
            runtime,
            python,
        };
        let python = sandbox
            .python3()
            .to_str()
            .ok_or(SandboxError::Invalid(
                "Python executable path must be UTF-8",
            ))?
            .to_owned();
        let probe = sandbox
            .run(
                &[
                    &python,
                    "-I",
                    "-S",
                    "-c",
                    r#"import errno, os, socket, sys, tempfile
def writable(path):
    try:
        fd, name = tempfile.mkstemp(dir=path)
        os.close(fd)
        os.unlink(name)
        return True
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EPERM, errno.EROFS):
            raise
        return False
expected = sys.argv[1] == 'rw'
if writable('.') != expected:
    sys.exit('workspace permissions do not match policy')
if sys.argv[2] and not writable(sys.argv[2]):
    sys.exit('output directory is not writable')
try:
    with socket.create_connection(('192.0.2.1', 80), timeout=1):
        sys.exit('network policy was not enforced')
except OSError as error:
    if error.errno not in (errno.EPERM, errno.EACCES):
        raise
"#,
                    if access == WorkspaceAccess::ReadOnly {
                        "ro"
                    } else {
                        "rw"
                    },
                    sandbox
                        .output
                        .as_deref()
                        .unwrap_or(Path::new(""))
                        .to_str()
                        .ok_or(SandboxError::Invalid("output path must be UTF-8"))?,
                ],
                None,
                Duration::from_secs(5),
            )
            .await?;
        if !probe.success {
            return Err(SandboxError::Unavailable(format!(
                "macOS sandbox probe failed (exit {:?}): {}{}",
                probe.code,
                String::from_utf8_lossy(&probe.stdout),
                probe.stderr
            )));
        }
        Ok(sandbox)
    }

    pub(crate) fn file_root(&self, root: &str) -> String {
        #[cfg(target_os = "macos")]
        {
            match root {
                "/workspace" => self.workspace.display().to_string(),
                "/output" => self
                    .output
                    .as_deref()
                    .expect("validated output mount")
                    .display()
                    .to_string(),
                _ => unreachable!("file roots are validated before mapping"),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            root.to_owned()
        }
    }

    pub(crate) fn python3(&self) -> &Path {
        #[cfg(target_os = "macos")]
        {
            &self.python
        }
        #[cfg(not(target_os = "macos"))]
        {
            Path::new("/usr/bin/python3")
        }
    }

    /// The only tool set that should be registered for filesystem and shell
    /// access when sandbox mode is selected. Do not also register host tools.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        tools::make_tools(self.clone())
    }
}

#[cfg(target_os = "macos")]
fn find_python3() -> Result<PathBuf, SandboxError> {
    [
        "/opt/homebrew/bin/python3",
        "/usr/local/bin/python3",
        "/usr/bin/python3",
    ]
    .iter()
    .find_map(|candidate| Path::new(candidate).canonicalize().ok())
    .ok_or_else(|| {
        SandboxError::Unavailable(
            "macOS sandbox requires Python 3 (install Xcode Command Line Tools or Homebrew Python)"
                .into(),
        )
    })
}

fn lock_writable_directory(path: &Path) -> Result<std::fs::File, SandboxError> {
    let dir = std::fs::File::open(path)?;
    dir.try_lock().map_err(|error| {
        SandboxError::Unavailable(format!(
            "lock writable directory {}: {error}",
            path.display()
        ))
    })?;
    Ok(dir)
}

fn task_dir(path: &Path) -> Result<PathBuf, SandboxError> {
    let path = path.canonicalize()?;
    if !path.is_dir()
        || path.parent().is_none()
        || ["/tmp", "/var", "/home", "/mnt", "/opt", "/srv"]
            .iter()
            .any(|root| path == Path::new(root))
        || std::env::var_os("HOME").is_some_and(|home| {
            PathBuf::from(home)
                .canonicalize()
                .is_ok_and(|home| home.starts_with(&path))
        })
        || ["/etc", "/proc", "/sys", "/dev", "/usr", "/run", "/var/run"]
            .iter()
            .any(|root| path.starts_with(root))
    {
        return Err(SandboxError::Invalid(
            "use a dedicated task directory, not a system or home root",
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    use serde_json::{json, Value};
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    use tapestry_protocol::{ToolCall, ToolCallId, ToolCallStatus, ToolResult};

    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    async fn run(sandbox: &Sandbox, name: &str, args: Value) -> ToolResult {
        let tools = sandbox.tools();
        let tool = tools.iter().find(|t| t.name() == name).unwrap();
        tool.execute(&ToolCall::new(ToolCallId::generate(), name, args))
            .await
    }

    #[test]
    fn root_is_not_a_task_directory() {
        #[cfg(unix)]
        assert!(task_dir(Path::new("/")).is_err());
        let path = tempfile::tempdir().unwrap();
        assert!(task_dir(path.path()).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn writable_directory_lock_excludes_other_writers_until_released() {
        let path = tempfile::tempdir().unwrap();
        let lease = lock_writable_directory(path.path()).unwrap();
        assert!(lock_writable_directory(path.path()).is_err());
        drop(lease);
        assert!(lock_writable_directory(path.path()).is_ok());
    }

    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    #[tokio::test]
    async fn unsupported_hosts_fail_closed() {
        let path = tempfile::tempdir().unwrap();
        assert!(matches!(
            Sandbox::bubblewrap(path.path(), None, WorkspaceAccess::ReadOnly).await,
            Err(SandboxError::Unsupported)
        ));
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[tokio::test]
    async fn linux_boundary_end_to_end() {
        use std::{fs, os::unix::fs::symlink};

        let workspace = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let secret = tempfile::NamedTempFile::new().unwrap();
        fs::write(secret.path(), "private fixture").unwrap();
        fs::write(workspace.path().join("example.txt"), "red blue blue").unwrap();
        symlink(secret.path(), workspace.path().join("link")).unwrap();
        let sandbox = match Sandbox::bubblewrap(
            workspace.path(),
            Some(output.path()),
            WorkspaceAccess::ReadOnly,
        )
        .await
        {
            Ok(sandbox) => sandbox,
            Err(e) if std::env::var_os("TAPESTRY_REQUIRE_SANDBOX_TEST").is_none() => {
                eprintln!("skipping Linux sandbox runtime test: {e}");
                return;
            }
            Err(e) => panic!("sandbox required for integration test: {e}"),
        };

        for args in [
            &["init", "--quiet"][..],
            &["add", "-N", "--", "example.txt"],
        ] {
            let result = std::process::Command::new("git")
                .current_dir(workspace.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let diff = run(
            &sandbox,
            "shell",
            json!({"command":"git --no-optional-locks diff --no-ext-diff -- example.txt"}),
        )
        .await;
        assert_eq!(diff.status, ToolCallStatus::Completed, "{}", diff.output);
        let captured: Value = serde_json::from_str(&diff.output).unwrap();
        assert!(captured["stdout"]
            .as_str()
            .unwrap()
            .contains("+red blue blue"));
        assert!(matches!(
            Sandbox::bubblewrap(workspace.path(), Some(output.path()), WorkspaceAccess::ReadOnly).await,
            Err(SandboxError::Unavailable(message)) if message.contains("lock writable directory")
        ));

        assert_eq!(
            run(&sandbox, "read_file", json!({"path":"example.txt"}))
                .await
                .output,
            "red blue blue"
        );
        for (tool, args) in [
            ("write_file", json!({"path":"example.txt","content":"new"})),
            (
                "edit_file",
                json!({"path":"example.txt","old_text":"red","new_text":"green"}),
            ),
            ("read_file", json!({"path":"link"})),
            (
                "shell",
                json!({"command":"echo new > /workspace/example.txt"}),
            ),
            ("shell", json!({"command":"cat /workspace/link"})),
            (
                "shell",
                json!({"command":"python3 -I -S -c 'import socket; socket.socket()'"}),
            ),
            ("shell", json!({"command":"sleep 5", "timeout_ms":30})),
        ] {
            let result = run(&sandbox, tool, args).await;
            assert_eq!(
                result.status,
                ToolCallStatus::Failed,
                "{tool}: {}",
                result.output
            );
        }
        assert_eq!(
            fs::read_to_string(workspace.path().join("example.txt")).unwrap(),
            "red blue blue"
        );
        for (tool, args) in [
            (
                "write_file",
                json!({"path":"/output/report.txt","content":"red blue blue"}),
            ),
            (
                "edit_file",
                json!({"path":"/output/report.txt","old_text":"red","new_text":"绿"}),
            ),
            (
                "shell",
                json!({"command":"test \"$HOME\" = /tmp && printf ok > /output/shell.txt"}),
            ),
        ] {
            let result = run(&sandbox, tool, args).await;
            assert_eq!(
                result.status,
                ToolCallStatus::Completed,
                "{tool}: {}",
                result.output
            );
        }
        let ambiguous = run(
            &sandbox,
            "edit_file",
            json!({"path":"/output/report.txt","old_text":"blue","new_text":"other"}),
        )
        .await;
        assert_eq!(ambiguous.status, ToolCallStatus::Failed);
        assert_eq!(
            fs::read_to_string(output.path().join("report.txt")).unwrap(),
            "绿 blue blue"
        );
        assert_eq!(
            fs::read_to_string(output.path().join("shell.txt")).unwrap(),
            "ok"
        );

        let capped = run(
            &sandbox,
            "shell",
            json!({"command":"head -c 1100000 /dev/zero | tr '\\000' x"}),
        )
        .await;
        assert_eq!(
            capped.status,
            ToolCallStatus::Completed,
            "{}",
            capped.output
        );
        let captured: Value = serde_json::from_str(&capped.output).unwrap();
        assert_eq!(captured["stdout_truncated"], true);
        assert_eq!(captured["stdout"].as_str().unwrap().len(), 1024 * 1024);

        let writable = Sandbox::bubblewrap(workspace.path(), None, WorkspaceAccess::ReadWrite)
            .await
            .unwrap();
        let edit = run(
            &writable,
            "edit_file",
            json!({"path":"/workspace/example.txt","old_text":"red","new_text":"green"}),
        )
        .await;
        assert_eq!(edit.status, ToolCallStatus::Completed, "{}", edit.output);
        assert_eq!(
            fs::read_to_string(workspace.path().join("example.txt")).unwrap(),
            "green blue blue"
        );
    }

    #[cfg(all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[tokio::test]
    async fn macos_boundary_end_to_end() {
        use std::fs;

        let workspace = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("input.txt"), "private fixture").unwrap();
        let sandbox = match Sandbox::macos(
            workspace.path(),
            Some(output.path()),
            WorkspaceAccess::ReadOnly,
        )
        .await
        {
            Ok(sandbox) => sandbox,
            Err(error) if std::env::var_os("TAPESTRY_REQUIRE_SANDBOX_TEST").is_none() => {
                eprintln!("skipping macOS sandbox runtime test: {error}");
                return;
            }
            Err(error) => panic!("sandbox required for integration test: {error}"),
        };

        assert_eq!(
            run(&sandbox, "read_file", json!({"path":"input.txt"}))
                .await
                .output,
            "private fixture"
        );
        for (command, succeeds) in [
            ("echo blocked > \"$TAPESTRY_WORKSPACE/blocked.txt\"", false),
            (
                "python3 -I -S -c 'import socket; socket.create_connection((\"192.0.2.1\", 80), timeout=1)'",
                false,
            ),
            ("cat /private/etc/master.passwd", false),
            ("printf ready > \"$TAPESTRY_OUTPUT/report.txt\"", true),
        ] {
            let result = run(&sandbox, "shell", json!({"command":command})).await;
            assert_eq!(
                result.status == ToolCallStatus::Completed,
                succeeds,
                "{command}: {}",
                result.output
            );
        }
        assert!(!workspace.path().join("blocked.txt").exists());
        assert_eq!(
            fs::read_to_string(output.path().join("report.txt")).unwrap(),
            "ready"
        );
        assert_eq!(
            run(
                &sandbox,
                "write_file",
                json!({"path":"/output/file-tool.txt","content":"mapped"})
            )
            .await
            .status,
            ToolCallStatus::Completed
        );
        assert_eq!(
            fs::read_to_string(output.path().join("file-tool.txt")).unwrap(),
            "mapped"
        );

        let writable = Sandbox::macos(workspace.path(), None, WorkspaceAccess::ReadWrite)
            .await
            .unwrap();
        assert_eq!(
            run(
                &writable,
                "write_file",
                json!({"path":"write-enabled.txt","content":"allowed"})
            )
            .await
            .status,
            ToolCallStatus::Completed
        );
        assert_eq!(
            fs::read_to_string(workspace.path().join("write-enabled.txt")).unwrap(),
            "allowed"
        );
    }
}
