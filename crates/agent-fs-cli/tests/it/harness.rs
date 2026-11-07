use std::process::Stdio;

use agent_fs_testkit::{JwtIssuer, TestServer};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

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
    pub async fn open() -> Self {
        Self {
            server: TestServer::spawn().await,
            token: None,
        }
    }

    /// A server in JWT mode, and the issuer whose tokens it accepts (see `as_token`).
    pub async fn jwt() -> (Self, JwtIssuer) {
        let (server, issuer) = TestServer::spawn_jwt().await;
        let fs = Self {
            server,
            token: None,
        };
        (fs, issuer)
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-fs"));
        command
            .env_remove("AGENT_FS_TOKEN")
            .env_remove("AGENT_FS_SERVER")
            .env_remove("AGENT_FS_TENANT")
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
        let mut child = command.args(args).spawn().expect("spawn agent-fs");
        let mut input = child.stdin.take().unwrap();
        input.write_all(stdin).await.unwrap();
        drop(input);
        let output = child.wait_with_output().await.unwrap();
        Ran {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stdout_bytes: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}
