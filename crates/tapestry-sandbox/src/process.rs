use crate::{Sandbox, SandboxError};

pub(crate) const LIMIT: usize = 1024 * 1024;

pub(crate) struct Output {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
impl Sandbox {
    pub(crate) async fn run(
        &self,
        _args: &[&str],
        _input: Option<Vec<u8>>,
        _timeout: std::time::Duration,
    ) -> Result<Output, SandboxError> {
        let _ = (&self.workspace, &self.output, self.access);
        Err(SandboxError::Unsupported)
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::io::{Seek, Write};
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::process::Command;

    use super::{Output, Sandbox, SandboxError, LIMIT};
    use crate::WorkspaceAccess;

    // Network namespaces do not isolate filesystem UNIX sockets. Deny socket
    // creation entirely (including io_uring), and reject alternate syscall ABIs.
    fn seccomp() -> std::io::Result<std::fs::File> {
        #[cfg(target_arch = "x86_64")]
        let arch = 0xc000_003e;
        #[cfg(target_arch = "aarch64")]
        let arch = 0xc000_00b7;
        const KILL: u32 = 0x8000_0000;
        const DENY: u32 = 0x0005_0000 | libc::EPERM as u32;
        let mut f = tempfile::tempfile()?;
        let mut insn = |code: u16, yes: u8, no: u8, value: u32| -> std::io::Result<()> {
            f.write_all(&code.to_ne_bytes())?;
            f.write_all(&[yes, no])?;
            f.write_all(&value.to_ne_bytes())
        };
        insn(0x20, 0, 0, 4)?; // seccomp_data.arch
        insn(0x15, 1, 0, arch)?;
        insn(0x06, 0, 0, KILL)?;
        insn(0x20, 0, 0, 0)?; // seccomp_data.nr
        #[cfg(target_arch = "x86_64")]
        {
            insn(0x45, 0, 1, 0x4000_0000)?; // x32 ABI
            insn(0x06, 0, 0, KILL)?;
        }
        for nr in [
            libc::SYS_socket,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
        ] {
            insn(0x15, 0, 1, nr as u32)?;
            insn(0x06, 0, 0, DENY)?;
        }
        insn(0x06, 0, 0, 0x7fff_0000)?; // ALLOW
        f.rewind()?;
        Ok(f)
    }

    async fn capture(mut reader: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
        let mut data = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 8192];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok((data, truncated));
            }
            let keep = n.min(LIMIT - data.len());
            data.extend_from_slice(&buf[..keep]);
            truncated |= keep < n;
        }
    }

    impl Sandbox {
        pub(crate) async fn run(
            &self,
            args: &[&str],
            input: Option<Vec<u8>>,
            timeout: Duration,
        ) -> Result<Output, SandboxError> {
            let filter = seccomp()?;
            let fd = filter.as_raw_fd();
            let mut command = Command::new("/usr/bin/bwrap");
            command.env_clear().args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--die-with-parent",
                "--new-session",
                "--cap-drop",
                "ALL",
                "--clearenv",
                "--setenv",
                "PATH",
                "/usr/bin:/bin",
                "--setenv",
                "HOME",
                "/tmp",
                "--setenv",
                "LC_ALL",
                "C.UTF-8",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--setenv",
                "TAPESTRY_WORKSPACE",
                "/workspace",
            ]);
            if self.output.is_some() {
                command.args(["--setenv", "TAPESTRY_OUTPUT", "/output"]);
            }
            for dir in [
                "/bin",
                "/lib",
                "/lib64",
                "/usr/bin",
                "/usr/lib",
                "/usr/lib64",
            ] {
                if Path::new(dir).exists() {
                    command.args(["--ro-bind", dir, dir]);
                }
            }
            command
                .arg(if self.access == WorkspaceAccess::ReadOnly {
                    "--ro-bind"
                } else {
                    "--bind"
                })
                .arg(&self.workspace)
                .arg("/workspace");
            if let Some(output) = &self.output {
                command.arg("--bind").arg(output).arg("/output");
            }
            command
                .args(["--remount-ro", "/", "--chdir", "/workspace", "--seccomp"])
                .arg(fd.to_string())
                .arg("--")
                .args(args)
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            // SAFETY: child-only fcntl, an async-signal-safe syscall; the parent
            // keeps ownership until spawn returns, and bwrap consumes the fd.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command
                .spawn()
                .map_err(|e| SandboxError::Unavailable(e.to_string()))?;
            drop(filter);
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            let stdin = child.stdin.take();
            let send = async move {
                if let (Some(mut pipe), Some(data)) = (stdin, input) {
                    if let Err(err) = pipe.write_all(&data).await {
                        if err.kind() != std::io::ErrorKind::BrokenPipe {
                            return Err(err);
                        }
                    }
                }
                Ok(())
            };
            let (status, (stdout, stdout_truncated), (stderr, stderr_truncated), ()) =
                tokio::time::timeout(timeout, async {
                    tokio::try_join!(child.wait(), capture(stdout), capture(stderr), send)
                })
                .await
                .map_err(|_| SandboxError::Timeout(timeout.as_millis() as u64))??;
            Ok(Output {
                success: status.success(),
                code: status.code(),
                stdout,
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                stdout_truncated,
                stderr_truncated,
            })
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::process::Command;

    use super::{Output, Sandbox, SandboxError, LIMIT};
    use crate::WorkspaceAccess;

    async fn capture(mut reader: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
        let mut data = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 8192];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok((data, truncated));
            }
            let keep = n.min(LIMIT - data.len());
            data.extend_from_slice(&buf[..keep]);
            truncated |= keep < n;
        }
    }

    fn profile_path(path: &Path) -> Result<String, SandboxError> {
        let path = path
            .to_str()
            .ok_or(SandboxError::Invalid("sandbox paths must be UTF-8"))?;
        if path.contains('\n') || path.contains('\r') {
            return Err(SandboxError::Invalid(
                "sandbox paths must not contain line breaks",
            ));
        }
        Ok(format!(
            "\"{}\"",
            path.replace('\\', "\\\\").replace('"', "\\\"")
        ))
    }

    fn profile(sandbox: &Sandbox) -> Result<String, SandboxError> {
        let python_root = if sandbox.python3().starts_with("/usr") {
            Path::new("/usr")
        } else {
            sandbox
                .python3()
                .parent()
                .and_then(Path::parent)
                .ok_or(SandboxError::Invalid("invalid Python installation path"))?
        };
        let mut profile = String::from(
            "(version 1)\n\
             (import \"system.sb\")\n\
             (deny default)\n\
             (deny file-read* (literal \"/private/etc/master.passwd\" \"/private/etc/passwd\" \"/private/var/db/DarwinDirectory/local/recordStore.data\"))\n\
             (allow process-exec*)\n\
             (allow process-fork)\n\
             (deny network*)\n\
             (allow file-read* (subpath \"/System\") (subpath \"/usr\") (subpath \"/bin\") (subpath \"/private/var/db/dyld\"))\n\
             (allow file-map-executable (subpath \"/usr/bin\") (subpath \"/bin\"))\n\
             (allow file-read* (literal \"/private/var/select/sh\"))\n\
             (allow file-read-metadata (path-ancestors \"/private/var/select/sh\"))\n",
        );
        profile.push_str(&format!(
            "(allow file-read* (subpath {}) (subpath {}))\n",
            profile_path(&sandbox.workspace)?,
            profile_path(sandbox.runtime.path())?,
        ));
        profile.push_str(&format!(
            "(allow file-read* file-map-executable (subpath {}))\n\
             (allow file-read-metadata (path-ancestors {}))\n",
            profile_path(python_root)?,
            profile_path(python_root)?
        ));
        profile.push_str(&format!(
            "(allow file-write* (subpath {}))\n",
            profile_path(sandbox.runtime.path())?
        ));
        if sandbox.access == WorkspaceAccess::ReadWrite {
            profile.push_str(&format!(
                "(allow file-write* (subpath {}))\n",
                profile_path(&sandbox.workspace)?
            ));
        }
        if let Some(output) = &sandbox.output {
            let output = profile_path(output)?;
            profile.push_str(&format!(
                "(allow file-read* (subpath {output}))\n\
                 (allow file-write* (subpath {output}))\n"
            ));
        }
        Ok(profile)
    }

    impl Sandbox {
        pub(crate) async fn run(
            &self,
            args: &[&str],
            input: Option<Vec<u8>>,
            timeout: Duration,
        ) -> Result<Output, SandboxError> {
            let profile = profile(self)?;
            let mut command = Command::new("/usr/bin/sandbox-exec");
            let python_dir = self
                .python3()
                .parent()
                .ok_or(SandboxError::Invalid("invalid Python installation path"))?;
            let path = format!("{}:/usr/bin:/bin", python_dir.display());
            command
                .env_clear()
                .args(["-p", &profile, "--"])
                .args(args)
                .current_dir(&self.workspace)
                .env("PATH", path)
                .env("HOME", self.runtime.path())
                .env("TMPDIR", self.runtime.path())
                .env("TAPESTRY_WORKSPACE", &self.workspace)
                .env(
                    "LC_ALL",
                    std::env::var("LC_ALL").unwrap_or_else(|_| "en_US.UTF-8".into()),
                )
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(output) = &self.output {
                command.env("TAPESTRY_OUTPUT", output);
            }
            let mut child = command
                .spawn()
                .map_err(|e| SandboxError::Unavailable(e.to_string()))?;
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            let stdin = child.stdin.take();
            let send = async move {
                if let (Some(mut pipe), Some(data)) = (stdin, input) {
                    if let Err(err) = pipe.write_all(&data).await {
                        if err.kind() != std::io::ErrorKind::BrokenPipe {
                            return Err(err);
                        }
                    }
                }
                Ok(())
            };
            let (status, (stdout, stdout_truncated), (stderr, stderr_truncated), ()) =
                tokio::time::timeout(timeout, async {
                    tokio::try_join!(child.wait(), capture(stdout), capture(stderr), send)
                })
                .await
                .map_err(|_| SandboxError::Timeout(timeout.as_millis() as u64))??;
            Ok(Output {
                success: status.success(),
                code: status.code(),
                stdout,
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                stdout_truncated,
                stderr_truncated,
            })
        }
    }
}
