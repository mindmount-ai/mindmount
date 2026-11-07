#![allow(dead_code)]

use std::process::Stdio;

use agent_fs_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use agent_fs_server::config::{AuthConfig, AuthMode, IssuerConfig};
use agent_fs_testkit::TestServer;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const ISSUER: &str = "agent-fs-cli-test";
const AUDIENCE: &str = "agent-fs-cli-test";
const TOKEN_TTL_SECS: i64 = 3600;
pub const ADMIN_SCOPE: &str = "fs:read fs:write fs:admin";
pub const USER_SCOPE: &str = "fs:read fs:write";

/// The CLI pointed at one test server, as one caller.
pub struct Fs {
    pub server: TestServer,
    token: Option<String>,
}

/// Signs tokens the server of `Fs::jwt` trusts.
pub struct Issuer {
    private_pem: String,
}

impl Issuer {
    pub fn token(&self, tenant: &str, subject: &str, scope: &str) -> String {
        let request = TokenRequest {
            issuer: ISSUER.to_owned(),
            audience: AUDIENCE.to_owned(),
            tenant: tenant.to_owned(),
            subject: subject.to_owned(),
            groups: Vec::new(),
            scope: scope.to_owned(),
            paths: None,
            expires_at: chrono::Utc::now().timestamp() + TOKEN_TTL_SECS,
        };
        mint_token(&self.private_pem, &request).expect("mint token")
    }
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

    pub async fn jwt() -> (Self, Issuer) {
        let keys = generate_keypair();
        let public_key_file =
            std::env::temp_dir().join(format!("agent-fs-cli-test-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&public_key_file, &keys.public_pem).expect("write public key");
        let server = TestServer::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: ISSUER.to_owned(),
                    audience: AUDIENCE.to_owned(),
                    jwks_url: None,
                    public_key_file: Some(public_key_file.clone()),
                    hs256_secret_env: None,
                }],
                allow_hs256: false,
            };
        })
        .await;
        let _ = std::fs::remove_file(&public_key_file);
        let fs = Self {
            server,
            token: None,
        };
        (
            fs,
            Issuer {
                private_pem: keys.private_pem,
            },
        )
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
