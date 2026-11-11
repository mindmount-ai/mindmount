use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::spki::der::pem::LineEnding;
use ed25519_dalek::pkcs8::{EncodePrivateKey, EncodePublicKey};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;

pub struct DevKeyPair {
    pub private_pem: String,
    pub public_pem: String,
}

pub fn generate_keypair() -> DevKeyPair {
    let secret: [u8; 32] = rand::random();
    let signing_key = SigningKey::from_bytes(&secret);
    DevKeyPair {
        private_pem: signing_key
            .to_pkcs8_pem(LineEnding::LF)
            .expect("encode private key")
            .to_string(),
        public_pem: signing_key
            .verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .expect("encode public key"),
    }
}

pub struct TokenRequest {
    pub issuer: String,
    pub audience: String,
    pub tenant: String,
    pub subject: String,
    pub groups: Vec<String>,
    pub scope: String,
    pub paths: Option<Vec<String>>,
    pub expires_at: i64,
}

pub fn mint_token(private_pem: &str, request: &TokenRequest) -> anyhow::Result<String> {
    let key = EncodingKey::from_ed_pem(private_pem.as_bytes())?;
    let mut claims = json!({
        "iss": request.issuer,
        "aud": request.audience,
        "exp": request.expires_at,
        "iat": chrono::Utc::now().timestamp(),
        "sub": request.subject,
        "tenant": request.tenant,
        "groups": request.groups,
        "scope": request.scope,
    });
    if let Some(paths) = &request.paths {
        claims["paths"] = json!(paths);
    }
    Ok(jsonwebtoken::encode(
        &Header::new(Algorithm::EdDSA),
        &claims,
        &key,
    )?)
}
