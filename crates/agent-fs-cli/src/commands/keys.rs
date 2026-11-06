use std::path::PathBuf;

use agent_fs_server::auth::dev::generate_keypair;
use clap::Subcommand;

use super::{Connection, DEV_KEYS_DIR, Run};

#[derive(Subcommand)]
pub enum KeysCommand {
    /// Write issuer.key (private) and issuer.pub (public) Ed25519 PEM files.
    Generate {
        #[arg(long, default_value = DEV_KEYS_DIR)]
        out: PathBuf,
    },
}

impl Run for KeysCommand {
    async fn run(self, _connection: &Connection) -> anyhow::Result<()> {
        let Self::Generate { out } = self;
        std::fs::create_dir_all(&out)?;
        let pair = generate_keypair();
        std::fs::write(out.join("issuer.key"), pair.private_pem)?;
        std::fs::write(out.join("issuer.pub"), pair.public_pem)?;
        println!("wrote {0}/issuer.key and {0}/issuer.pub", out.display());
        Ok(())
    }
}
