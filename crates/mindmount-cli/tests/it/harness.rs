use std::process::Stdio;

use mindmount_testkit::TestServer;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

/// The CLI pointed at one test server, as one caller.
pub struct Fs {
    pub server: TestServer,
    token: Option<String>,
}

/// One finished run of the binary.
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stdout_bytes: Vec<u8>,
    pub stderr: String,
}

impl Ran {
    /// Asserts exit status 0.
    pub fn assert_success(self) -> Self {
        assert_eq!(
            self.code, 0,
            "stderr: {}\nstdout: {}",
            self.stderr, self.stdout
        );
        self
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {}", self.stdout))
    }
}

impl Fs {
    /// A server in open mode: the binary runs with `--tenant` and no token, as root.
    pub async fn open() -> Self {
        Self {
            server: TestServer::spawn_open().await,
            token: None,
        }
    }

    /// A server in JWT mode; mint tokens with `server.issuer()` and run with `as_token`.
    pub async fn signed() -> Self {
        Self {
            server: TestServer::spawn().await,
            token: None,
        }
    }

    pub fn as_token(&self, token: String) -> Self {
        Self {
            server: self.server.clone(),
            token: Some(token),
        }
    }

    pub async fn run(&self, args: &[&str]) -> Ran {
        self.run_stdin(args, &[]).await
    }

    pub async fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Ran {
        let mut child = self.spawn(args);
        let mut input = child.stdin.take().unwrap();
        input.write_all(stdin).await.unwrap();
        drop(input);
        Ran::from(child.wait_with_output().await.unwrap())
    }

    /// Runs with stdout already closed by its reader, as in `mindmount ls / | head -0`. The read
    /// end is dropped right after the spawn, long before the binary has its server answer, so
    /// its first stdout write fails with `EPIPE`.
    pub async fn run_with_stdout_closed(&self, args: &[&str]) -> Ran {
        let mut child = self.spawn(args);
        drop(child.stdout.take());
        drop(child.stdin.take());
        Ran::from(child.wait_with_output().await.unwrap())
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mindmount"));
        command
            .env_remove("MINDMOUNT_TOKEN")
            .env_remove("MINDMOUNT_TOKEN_FILE")
            .env_remove("MINDMOUNT_SERVER")
            .env_remove("MINDMOUNT_TENANT")
            .args([
                "--server",
                &self.server.base_url,
                "--tenant",
                &self.server.tenant,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = &self.token {
            command.args(["--token", token]);
        }
        command.args(args).spawn().expect("spawn mindmount")
    }
}

impl From<std::process::Output> for Ran {
    fn from(output: std::process::Output) -> Self {
        Self {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            stdout_bytes: output.stdout,
        }
    }
}
