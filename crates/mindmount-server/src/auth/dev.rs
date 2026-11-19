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
    pub act: Option<String>,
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
    if let Some(act) = &request.act {
        claims["act"] = json!({ "sub": act });
    }
    Ok(jsonwebtoken::encode(
        &Header::new(Algorithm::EdDSA),
        &claims,
        &key,
    )?)
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};

    use super::*;

    fn claims_of(act: Option<&str>) -> Value {
        let pair = generate_keypair();
        let token = mint_token(
            &pair.private_pem,
            &TokenRequest {
                issuer: "iss".into(),
                audience: "aud".into(),
                tenant: "t".into(),
                subject: "alice".into(),
                groups: vec![],
                scope: "fs:read".into(),
                paths: None,
                act: act.map(str::to_owned),
                expires_at: chrono::Utc::now().timestamp() + 60,
            },
        )
        .unwrap();
        let payload = token.split('.').nth(1).unwrap();
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
    }

    #[test]
    fn mint_token_writes_act_only_when_given() {
        assert_eq!(
            claims_of(Some("claude-code"))["act"],
            json!({"sub": "claude-code"})
        );
        assert!(claims_of(None).get("act").is_none());
    }
}
