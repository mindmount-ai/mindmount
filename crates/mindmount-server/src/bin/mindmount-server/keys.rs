use std::fs::{OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Subcommand;
use mindmount_server::auth::dev::generate_keypair;

const DEV_KEYS_DIR: &str = "./dev-keys";
const PRIVATE_KEY_FILE: &str = "issuer.key";
const PUBLIC_KEY_FILE: &str = "issuer.pub";
/// The private key signs tokens for any tenant: readable by its owner only.
const PRIVATE_KEY_MODE: u32 = 0o600;
const PUBLIC_KEY_MODE: u32 = 0o644;

#[derive(Subcommand)]
pub enum KeysCommand {
    /// Write issuer.key (private) and issuer.pub (public) Ed25519 PEM files.
    Generate {
        #[arg(long, default_value = DEV_KEYS_DIR)]
        out: PathBuf,
        /// Replace an existing key pair (tokens signed with the old key stop working).
        #[arg(long)]
        force: bool,
    },
}

impl KeysCommand {
    pub async fn run(self) -> anyhow::Result<()> {
        let Self::Generate { out, force } = self;
        std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
        let private = out.join(PRIVATE_KEY_FILE);
        let public = out.join(PUBLIC_KEY_FILE);
        if !force && let Some(existing) = [&private, &public].into_iter().find(|p| p.exists()) {
            bail!(
                "{} already exists; pass --force to replace the key pair",
                existing.display()
            );
        }
        let pair = generate_keypair();
        write_key(&private, &pair.private_pem, PRIVATE_KEY_MODE, force)?;
        write_key(&public, &pair.public_pem, PUBLIC_KEY_MODE, force)?;
        println!("wrote {} and {}", private.display(), public.display());
        Ok(())
    }
}

/// `create_new` unless replacing, so a key appearing between the check and the write is
/// never overwritten. The mode is set again because `mode` applies only to a new file.
fn write_key(path: &Path, pem: &str, mode: u32, replace: bool) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).mode(mode);
    if replace {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_permissions(Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))?;
    file.write_all(pem.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;

    use super::write_key;

    #[test]
    fn a_failed_write_names_the_key_file() {
        let error = write_key(Path::new("/dev/full"), "pem", 0o600, true).unwrap_err();
        assert!(format!("{error:#}").contains("/dev/full"), "{error:#}");
    }
}
