use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Context;
use axum::http::{HeaderMap, header};
use base64::Engine;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, JwkSet, KeyAlgorithm};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use mindmount_proto::path::FsPath;
use reqwest::Url;
use serde::Deserialize;
use tokio::time::MissedTickBehavior;

use super::{Authenticate, Caller, Identity, Scopes, is_valid_tenant_id, name_rule_violation};
use crate::config::{AuthConfig, AuthMode, IssuerConfig, IssuerKeys};
use crate::error::{AppError, AppResult};

const CLOCK_SKEW_SECS: u64 = 60;
/// What a refused token is told, whether it is invalid or past its `exp`.
pub const INVALID_OR_EXPIRED: &str = "invalid or expired token";
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_HS256_SECRET_BYTES: usize = 32;
const JWKS_REFRESH: Duration = Duration::from_secs(600);
/// A token naming an unknown key id refetches the JWKS at most this often per issuer, so
/// forged key ids cannot make the server hammer the issuer.
const JWKS_ON_DEMAND_INTERVAL: Duration = Duration::from_secs(30);
const ASYMMETRIC_ALGORITHMS: [Algorithm; 3] =
    [Algorithm::EdDSA, Algorithm::ES256, Algorithm::RS256];

/// DER of the prime256v1 (P-256) curve OID, 1.2.840.10045.3.1.7.
const P256_CURVE_OID_DER: [u8; 10] = [0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];

#[derive(Deserialize)]
struct Claims {
    sub: String,
    /// Seconds since the Unix epoch; the validation requires it.
    exp: u64,
    tenant: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    paths: Option<Vec<String>>,
    /// RFC 8693 actor claim. Missing and `null` both read as `None`; any other value is
    /// kept raw so that `actor_of` refuses it rather than the decoder.
    #[serde(default)]
    act: Option<serde_json::Value>,
}

const ACT_SHAPE_RULE: &str = "act must be an object with a string sub";

/// The actor a token names: its `act.sub`, else `principal`. Other keys in `act`, a nested
/// `act` included, are ignored. The error is fixed text, never the claim's value.
fn actor_of(act: Option<serde_json::Value>, principal: &str) -> Result<String, &'static str> {
    let Some(act) = act else {
        return Ok(principal.to_owned());
    };
    let serde_json::Value::Object(mut act) = act else {
        return Err(ACT_SHAPE_RULE);
    };
    let Some(serde_json::Value::String(actor)) = act.remove("sub") else {
        return Err(ACT_SHAPE_RULE);
    };
    match name_rule_violation(&actor) {
        Some(rule) => Err(rule),
        None => Ok(actor),
    }
}

struct VerifyKey {
    kid: Option<String>,
    algorithm: Algorithm,
    key: DecodingKey,
}

/// Why a token was refused, for the log. It holds a jsonwebtoken error kind and an
/// algorithm, never the token or its claims.
#[derive(Debug)]
#[expect(
    dead_code,
    reason = "the fields are read only through Debug, by the log line"
)]
enum Rejection {
    Header(ErrorKind),
    AlgorithmNotAllowed(Algorithm),
    NoMatchingKey(Algorithm),
    Invalid(ErrorKind),
}

/// Kinds that wrap decoder text (serde, UTF-8, base64) can echo bytes of the token, so
/// they are logged as `InvalidToken`.
fn safe_kind(kind: ErrorKind) -> ErrorKind {
    match kind {
        ErrorKind::Json(_) | ErrorKind::Utf8(_) | ErrorKind::Base64(_) => ErrorKind::InvalidToken,
        other => other,
    }
}

pub struct TrustedIssuer {
    issuer: String,
    audience: String,
    keys: RwLock<Vec<VerifyKey>>,
    /// Set for a JWKS issuer, whose keys can be refetched when a token names an unknown key.
    jwks: Option<JwksSource>,
}

impl TrustedIssuer {
    /// The checks every token for this issuer passes, whatever key signed it.
    fn validation(&self, algorithm: Algorithm) -> Validation {
        let mut validation = Validation::new(algorithm);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.leeway = CLOCK_SKEW_SECS;
        validation.validate_nbf = true;
        validation
    }

    pub fn from_public_pem(issuer: String, audience: String, pem: &str) -> anyhow::Result<Self> {
        let key = pem_key(pem)?;
        Ok(Self {
            issuer,
            audience,
            keys: RwLock::new(vec![key]),
            jwks: None,
        })
    }

    fn from_hs256_secret(issuer: String, audience: String, secret: &[u8]) -> Self {
        let key = VerifyKey {
            kid: None,
            algorithm: Algorithm::HS256,
            key: DecodingKey::from_secret(secret),
        };
        Self {
            issuer,
            audience,
            keys: RwLock::new(vec![key]),
            jwks: None,
        }
    }

    async fn from_jwks(
        client: &reqwest::Client,
        config: &IssuerConfig,
        url: Url,
    ) -> anyhow::Result<Self> {
        let keys = fetch_jwks(client, url.as_str())
            .await
            .with_context(|| format!("fetching JWKS for issuer {}", config.issuer))?;
        Ok(Self {
            issuer: config.issuer.clone(),
            audience: config.audience.clone(),
            keys: RwLock::new(keys),
            jwks: Some(JwksSource {
                client: client.clone(),
                url: url.into(),
                last_on_demand_fetch: tokio::sync::Mutex::new(None),
            }),
        })
    }

    fn replace_keys(&self, keys: Vec<VerifyKey>) {
        *self.keys.write().expect("issuer keys lock") = keys;
    }

    fn knows_kid(&self, kid: &str) -> bool {
        self.keys
            .read()
            .expect("issuer keys lock")
            .iter()
            .any(|key| key.kid.as_deref() == Some(kid))
    }

    /// Keeps the previous keys when the fetch fails or returns none usable.
    async fn refetch(&self, client: &reqwest::Client, url: &str) -> bool {
        match fetch_jwks(client, url).await {
            Ok(fresh) if !fresh.is_empty() => {
                self.replace_keys(fresh);
                true
            }
            Ok(_) => {
                tracing::warn!(%url, "JWKS returned no usable keys; keeping previous keys");
                false
            }
            Err(error) => {
                tracing::warn!(%url, error = %format!("{error:#}"), "JWKS refresh failed; keeping previous keys");
                false
            }
        }
    }

    /// Whether this JWKS issuer has `kid` now: another request may have fetched it since the
    /// token was checked, or the issuer rotated it in and this call refetches. One fetch runs
    /// at a time per issuer, and callers wait for it rather than being turned away.
    async fn obtain_kid(&self, kid: &str) -> bool {
        let Some(source) = &self.jwks else {
            return false;
        };
        if self.knows_kid(kid) {
            return true;
        }
        let mut last_fetch = source.last_on_demand_fetch.lock().await;
        if self.knows_kid(kid) {
            return true;
        }
        let now = Instant::now();
        if !on_demand_fetch_due(*last_fetch, now) {
            return false;
        }
        *last_fetch = Some(now);
        self.refetch(&source.client, &source.url).await && self.knows_kid(kid)
    }
}

struct JwksSource {
    client: reqwest::Client,
    url: String,
    /// Held while an on-demand fetch runs, so concurrent callers share it.
    last_on_demand_fetch: tokio::sync::Mutex<Option<Instant>>,
}

fn on_demand_fetch_due(last_fetch: Option<Instant>, now: Instant) -> bool {
    last_fetch.is_none_or(|at| now.saturating_duration_since(at) >= JWKS_ON_DEMAND_INTERVAL)
}

/// ES256 signatures are only defined on P-256, and `from_ec_pem` accepts other curves, so a
/// key on another curve would load and then fail every token with a misleading error.
fn is_p256_spki(pem: &str) -> bool {
    let body: String = pem
        .lines()
        .map(str::trim)
        .skip_while(|line| !line.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|line| !line.starts_with("-----END"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .is_ok_and(|der| {
            der.windows(P256_CURVE_OID_DER.len())
                .any(|window| window == P256_CURVE_OID_DER)
        })
}

fn pem_key(pem: &str) -> anyhow::Result<VerifyKey> {
    let bytes = pem.as_bytes();
    if let Ok(key) = DecodingKey::from_ed_pem(bytes) {
        return Ok(VerifyKey {
            kid: None,
            algorithm: Algorithm::EdDSA,
            key,
        });
    }
    if let Ok(key) = DecodingKey::from_ec_pem(bytes) {
        anyhow::ensure!(
            is_p256_spki(pem),
            "unsupported EC public key: only P-256 (ES256) is accepted"
        );
        return Ok(VerifyKey {
            kid: None,
            algorithm: Algorithm::ES256,
            key,
        });
    }
    if let Ok(key) = DecodingKey::from_rsa_pem(bytes) {
        return Ok(VerifyKey {
            kid: None,
            algorithm: Algorithm::RS256,
            key,
        });
    }
    anyhow::bail!("unsupported public key: expected an Ed25519, P-256, or RSA PEM")
}

fn jwks_keys(set: &JwkSet) -> Vec<VerifyKey> {
    set.keys
        .iter()
        .filter_map(|jwk| {
            let algorithm =
                match (jwk.common.key_algorithm, &jwk.algorithm) {
                    (Some(KeyAlgorithm::EdDSA), _)
                    | (None, AlgorithmParameters::OctetKeyPair(_)) => Algorithm::EdDSA,
                    (
                        Some(KeyAlgorithm::ES256) | None,
                        AlgorithmParameters::EllipticCurve(params),
                    ) if params.curve == EllipticCurve::P256 => Algorithm::ES256,
                    (Some(KeyAlgorithm::RS256), _) | (None, AlgorithmParameters::RSA(_)) => {
                        Algorithm::RS256
                    }
                    _ => return None,
                };
            let key = DecodingKey::from_jwk(jwk).ok()?;
            Some(VerifyKey {
                kid: jwk.common.key_id.clone(),
                algorithm,
                key,
            })
        })
        .collect()
}

async fn fetch_jwks(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<VerifyKey>> {
    let set: JwkSet = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(jwks_keys(&set))
}

pub struct JwtAuthenticator {
    issuers: Vec<Arc<TrustedIssuer>>,
    allow_hs256: bool,
}

impl JwtAuthenticator {
    pub fn new(issuers: Vec<Arc<TrustedIssuer>>, allow_hs256: bool) -> Self {
        Self {
            issuers,
            allow_hs256,
        }
    }

    pub async fn from_config(config: &AuthConfig) -> anyhow::Result<Self> {
        config.validate()?;
        anyhow::ensure!(
            !config.issuers.is_empty(),
            "auth.mode = jwt needs at least one [[auth.issuers]]"
        );
        let client = reqwest::Client::builder()
            .timeout(JWKS_FETCH_TIMEOUT)
            .build()?;
        let mut issuers = Vec::new();
        for issuer in &config.issuers {
            issuers.push(load_issuer(&client, issuer).await?);
        }
        Ok(Self::new(issuers, config.allow_hs256))
    }

    fn algorithm_allowed(&self, algorithm: Algorithm) -> bool {
        ASYMMETRIC_ALGORITHMS.contains(&algorithm)
            || (self.allow_hs256 && algorithm == Algorithm::HS256)
    }

    fn verify(&self, token: &str) -> Result<Claims, Rejection> {
        #[cfg(test)]
        VERIFICATIONS.with(|count| count.set(count.get() + 1));
        let header = decode_header(token)
            .map_err(|error| Rejection::Header(safe_kind(error.into_kind())))?;
        if !self.algorithm_allowed(header.alg) {
            return Err(Rejection::AlgorithmNotAllowed(header.alg));
        }
        let mut rejection = Rejection::NoMatchingKey(header.alg);
        for issuer in &self.issuers {
            let validation = issuer.validation(header.alg);
            let keys = issuer.keys.read().expect("issuer keys lock");
            let candidates = keys
                .iter()
                .filter(|k| k.algorithm == header.alg)
                .filter(|k| header.kid.is_none() || k.kid.is_none() || k.kid == header.kid);
            for candidate in candidates {
                match decode::<Claims>(token, &candidate.key, &validation) {
                    Ok(data) => return Ok(data.claims),
                    Err(error) => rejection = Rejection::Invalid(safe_kind(error.into_kind())),
                }
            }
        }
        Err(rejection)
    }

    /// When verification fails for a token naming a key id, each JWKS issuer that did not
    /// know that key before the verification makes sure it has it now (refetching at most
    /// once per `JWKS_ON_DEMAND_INTERVAL`), and the token is verified again if any of them
    /// has it. A key known beforehand was already tried: a second verification could not
    /// change the answer. The rejection is the second verification's when a key was
    /// obtained, the first's otherwise.
    async fn verify_with_refresh(&self, token: &str) -> Result<Claims, Rejection> {
        let kid = decode_header(token)
            .ok()
            .filter(|header| self.algorithm_allowed(header.alg))
            .and_then(|header| header.kid);
        let lacking_kid: Vec<&TrustedIssuer> = match &kid {
            Some(kid) => self
                .issuers
                .iter()
                .filter(|issuer| issuer.jwks.is_some() && !issuer.knows_kid(kid))
                .map(|issuer| &**issuer)
                .collect(),
            None => Vec::new(),
        };
        let rejection = match self.verify(token) {
            Ok(claims) => return Ok(claims),
            Err(rejection) => rejection,
        };
        let Some(kid) = kid else {
            return Err(rejection);
        };
        let mut obtained = false;
        for issuer in lacking_kid {
            obtained |= issuer.obtain_kid(&kid).await;
        }
        if obtained {
            self.verify(token)
        } else {
            Err(rejection)
        }
    }
}

#[cfg(test)]
thread_local! {
    /// `verify` calls on this thread; `#[tokio::test]` runs a test on one thread.
    static VERIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Returns an `Arc` because a JWKS issuer is shared with its background refresher.
async fn load_issuer(
    client: &reqwest::Client,
    config: &IssuerConfig,
) -> anyhow::Result<Arc<TrustedIssuer>> {
    match &config.keys {
        IssuerKeys::PublicKeyFile(file) => {
            let pem = std::fs::read_to_string(file)
                .with_context(|| format!("issuer {}: reading {}", config.issuer, file.display()))?;
            Ok(Arc::new(TrustedIssuer::from_public_pem(
                config.issuer.clone(),
                config.audience.clone(),
                &pem,
            )?))
        }
        IssuerKeys::Jwks(url) => {
            let issuer = Arc::new(TrustedIssuer::from_jwks(client, config, url.clone()).await?);
            spawn_jwks_refresh(&issuer);
            Ok(issuer)
        }
        IssuerKeys::Hs256Env(env_name) => load_hs256_issuer(config, env_name),
    }
}

fn load_hs256_issuer(config: &IssuerConfig, env_name: &str) -> anyhow::Result<Arc<TrustedIssuer>> {
    let secret = read_secret_env(env_name).with_context(|| {
        format!(
            "issuer {}: reading hs256_secret_env {env_name}",
            config.issuer
        )
    })?;
    validate_hs256_secret(&secret)
        .with_context(|| format!("issuer {}: hs256_secret_env {env_name}", config.issuer))?;
    Ok(Arc::new(TrustedIssuer::from_hs256_secret(
        config.issuer.clone(),
        config.audience.clone(),
        secret.as_bytes(),
    )))
}

fn read_secret_env(name: &str) -> anyhow::Result<String> {
    secret_from_var(name, std::env::var(name))
}

/// `VarError::NotUnicode` displays the value, so the error is rebuilt without it.
fn secret_from_var(
    name: &str,
    value: Result<String, std::env::VarError>,
) -> anyhow::Result<String> {
    value.map_err(|error| match error {
        std::env::VarError::NotPresent => anyhow::anyhow!("environment variable {name} is not set"),
        std::env::VarError::NotUnicode(_) => {
            anyhow::anyhow!("environment variable {name} is not valid UTF-8")
        }
    })
}

fn validate_hs256_secret(secret: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        secret.len() >= MIN_HS256_SECRET_BYTES,
        "HS256 secret must be at least {MIN_HS256_SECRET_BYTES} bytes"
    );
    Ok(())
}

/// Holds a `Weak`, so the refresher ends at its next tick once the last authenticator sharing
/// the issuer is dropped, instead of keeping the issuer alive forever.
fn spawn_jwks_refresh(issuer: &Arc<TrustedIssuer>) {
    let issuer = Arc::downgrade(issuer);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(JWKS_REFRESH);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(issuer) = issuer.upgrade() else {
                return;
            };
            let Some(source) = &issuer.jwks else {
                return;
            };
            issuer.refetch(&source.client, &source.url).await;
        }
    });
}

const BEARER_SCHEME: &str = "Bearer";

/// The token of an `Authorization: Bearer <token>` header. The scheme is matched ignoring ASCII
/// case (RFC 9110 §11.1: auth schemes are case-insensitive).
fn bearer_token(headers: &HeaderMap) -> AppResult<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(BEARER_SCHEME))
        .map(|(_, token)| token.trim_start_matches(' '))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| AppError::unauthenticated("missing bearer token"))
}

#[async_trait::async_trait]
impl Authenticate for JwtAuthenticator {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Identity> {
        let token = bearer_token(headers)?;
        let claims = self.verify_with_refresh(token).await.map_err(|rejection| {
            // The reason and the algorithm only: never the token, which is a credential.
            tracing::debug!(reason = ?rejection, "token rejected");
            AppError::unauthenticated(INVALID_OR_EXPIRED)
        })?;
        if !is_valid_tenant_id(&claims.tenant) {
            return Err(AppError::unauthenticated(
                "token has an invalid tenant claim",
            ));
        }
        if let Some(rule) = name_rule_violation(&claims.sub) {
            return Err(AppError::unauthenticated(format!(
                "token has an invalid sub claim: {rule}"
            )));
        }
        let actor = actor_of(claims.act, &claims.sub).map_err(|rule| {
            AppError::unauthenticated(format!("token has an invalid act claim: {rule}"))
        })?;
        let paths = claims
            .paths
            .map(|raw| {
                raw.iter()
                    .map(|p| FsPath::parse(p))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(|_| AppError::unauthenticated("token has an invalid paths claim"))?;
        // An `exp` past what the clock can hold is refused, never a panic on every route.
        let expires_at = UNIX_EPOCH
            .checked_add(Duration::from_secs(claims.exp))
            .ok_or_else(|| AppError::unauthenticated(INVALID_OR_EXPIRED))?;
        Ok(Identity {
            tenant_external_id: claims.tenant,
            caller: Caller {
                principal: claims.sub,
                groups: claims.groups,
                scopes: Scopes::parse(&claims.scope),
                paths,
            },
            actor,
            expires_at: Some(expires_at),
        })
    }

    fn mode(&self) -> AuthMode {
        AuthMode::Jwt
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::{HeaderMap, HeaderValue, header};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;
    use mindmount_proto::error::ErrorCode;

    use crate::auth::Authenticate;
    use crate::auth::dev::{TokenRequest, generate_keypair, mint_token};
    use crate::log_capture::capture_logs_async;

    const ISSUER: &str = "https://issuer.test";
    const AUDIENCE: &str = "mindmount";

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn request(expires_at: i64) -> TokenRequest {
        TokenRequest {
            issuer: ISSUER.into(),
            audience: AUDIENCE.into(),
            tenant: "acme".into(),
            subject: "user_1".into(),
            groups: vec!["team_a".into()],
            scope: "fs:read fs:write".into(),
            paths: Some(vec!["/projects/p-1".into()]),
            act: None,
            expires_at,
        }
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    fn authenticator(public_pem: &str, audience: &str) -> JwtAuthenticator {
        let keys =
            TrustedIssuer::from_public_pem(ISSUER.into(), audience.into(), public_pem).unwrap();
        JwtAuthenticator::new(vec![Arc::new(keys)], false)
    }

    /// The message of a token that fails verification; distinct from the missing-token and
    /// claim messages, so each assert names the check that refused.
    const INVALID_TOKEN: &str = "invalid or expired token";

    /// Every JWT rejection is `unauthenticated` (a 401), never a retryable or internal error.
    /// Returns its message.
    async fn rejection(auth: &JwtAuthenticator, headers: &HeaderMap) -> String {
        let error = auth
            .authenticate(headers)
            .await
            .expect_err("the request is rejected");
        assert_eq!(error.code, ErrorCode::Unauthenticated, "{error}");
        error.message
    }

    #[tokio::test]
    async fn the_bearer_scheme_is_case_insensitive() {
        let keys = generate_keypair();
        let token = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        for scheme in ["bearer", "BEARER", "Bearer"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("{scheme} {token}")).unwrap(),
            );
            assert!(auth.authenticate(&headers).await.is_ok(), "{scheme}");
        }
        for refused in [
            format!("Basic {token}"),
            "Bearer".to_owned(),
            "Bearer ".to_owned(),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&refused).unwrap(),
            );
            assert!(auth.authenticate(&headers).await.is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn accepts_a_valid_token() {
        let keys = generate_keypair();
        let token = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        let identity = authenticator(&keys.public_pem, AUDIENCE)
            .authenticate(&bearer(&token))
            .await
            .unwrap();
        assert_eq!(identity.tenant_external_id, "acme");
        assert_eq!(identity.caller.principal, "user_1");
        assert_eq!(identity.caller.groups, vec!["team_a".to_string()]);
        assert_eq!(
            identity.caller.scopes,
            Scopes {
                read: true,
                write: true,
                ..Scopes::default()
            },
            "no history without its scope"
        );
        assert!(!identity.caller.bypasses_acl());
        assert_eq!(identity.caller.paths.unwrap()[0].as_str(), "/projects/p-1");
    }

    #[tokio::test]
    async fn a_token_carries_the_history_scopes() {
        let keys = generate_keypair();
        let mut history = request(now() + 300);
        history.scope = "fs:read fs:history fs:versions".into();
        let token = mint_token(&keys.private_pem, &history).unwrap();
        let identity = authenticator(&keys.public_pem, AUDIENCE)
            .authenticate(&bearer(&token))
            .await
            .unwrap();
        let scopes = identity.caller.scopes;
        assert!(scopes.read && scopes.history && scopes.versions && !scopes.write);
    }

    #[tokio::test]
    async fn a_wrong_audience_is_logged_as_the_reason_and_never_the_token() {
        let keys = generate_keypair();
        let token = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        let auth = authenticator(&keys.public_pem, "someone-else");
        let headers = bearer(&token);

        let (_result, log) = capture_logs_async(auth.authenticate(&headers)).await;
        assert!(log.contains("InvalidAudience"), "{log}");
        assert!(!log.contains(&token), "{log}");
    }

    #[tokio::test]
    async fn an_unknown_algorithm_string_is_not_echoed_in_the_log() {
        const SECRET_LOOKING: &str = "alg-s3cr3t-marker-9f2c";
        let keys = generate_keypair();
        let header = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"{SECRET_LOOKING}","typ":"JWT"}}"#));
        let claims = URL_SAFE_NO_PAD.encode(r#"{"sub":"x"}"#);
        let token = format!("{header}.{claims}.c2ln");
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        let headers = bearer(&token);

        let (result, log) = capture_logs_async(auth.authenticate(&headers)).await;
        assert_eq!(result.unwrap_err().message, INVALID_TOKEN);
        assert!(log.contains("token rejected"), "{log}");
        assert!(!log.contains(SECRET_LOOKING), "{log}");
    }

    #[tokio::test]
    async fn a_token_for_a_disallowed_algorithm_logs_the_algorithm() {
        let keys = generate_keypair();
        let hs = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                                "sub": "x", "tenant": "t", "scope": "fs:admin"}),
            &jsonwebtoken::EncodingKey::from_secret(b"secret"),
        )
        .unwrap();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        let headers = bearer(&hs);

        let (_result, log) = capture_logs_async(auth.authenticate(&headers)).await;
        assert!(log.contains("AlgorithmNotAllowed"), "{log}");
        assert!(log.contains("HS256"), "{log}");
    }

    #[tokio::test]
    async fn rejects_expired_wrong_audience_and_missing_tokens() {
        let keys = generate_keypair();
        let expired = mint_token(&keys.private_pem, &request(now() - 600)).unwrap();
        assert_eq!(
            rejection(
                &authenticator(&keys.public_pem, AUDIENCE),
                &bearer(&expired)
            )
            .await,
            INVALID_TOKEN
        );

        let valid = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, "other"), &bearer(&valid)).await,
            INVALID_TOKEN
        );
        assert_eq!(
            rejection(
                &authenticator(&keys.public_pem, AUDIENCE),
                &HeaderMap::new()
            )
            .await,
            "missing bearer token"
        );
    }

    /// A token signed like `mint_token`'s, with a `nbf` claim (which `mint_token` never sets).
    fn token_not_before(private_pem: &str, not_before: i64) -> String {
        let claims = serde_json::json!({
            "iss": ISSUER, "aud": AUDIENCE, "exp": now() + 3600, "nbf": not_before,
            "sub": "user_1", "tenant": "acme", "scope": "fs:read",
        });
        let key = jsonwebtoken::EncodingKey::from_ed_pem(private_pem.as_bytes()).unwrap();
        jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::EdDSA), &claims, &key).unwrap()
    }

    #[tokio::test]
    async fn an_exp_past_the_clock_is_refused_like_an_invalid_token() {
        let keys = generate_keypair();
        let claims = serde_json::json!({
            "iss": ISSUER, "aud": AUDIENCE, "exp": u64::MAX,
            "sub": "user_1", "tenant": "acme", "scope": "fs:read",
        });
        let key = jsonwebtoken::EncodingKey::from_ed_pem(keys.private_pem.as_bytes()).unwrap();
        let token =
            jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::EdDSA), &claims, &key)
                .unwrap();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        assert_eq!(rejection(&auth, &bearer(&token)).await, INVALID_TOKEN);
    }

    #[tokio::test]
    async fn rejects_a_token_that_is_not_valid_yet() {
        let keys = generate_keypair();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        let future = token_not_before(&keys.private_pem, now() + 600);
        assert_eq!(rejection(&auth, &bearer(&future)).await, INVALID_TOKEN);
        let within_skew = token_not_before(&keys.private_pem, now() + 30);
        assert!(auth.authenticate(&bearer(&within_skew)).await.is_ok());
        let past = token_not_before(&keys.private_pem, now() - 30);
        assert!(auth.authenticate(&bearer(&past)).await.is_ok());
    }

    #[tokio::test]
    async fn rejects_a_token_signed_by_another_key() {
        let signer = generate_keypair();
        let other = generate_keypair();
        let token = mint_token(&signer.private_pem, &request(now() + 300)).unwrap();
        assert_eq!(
            rejection(&authenticator(&other.public_pem, AUDIENCE), &bearer(&token)).await,
            INVALID_TOKEN
        );
    }

    #[tokio::test]
    async fn rejects_alg_none_and_unconfigured_hs256() {
        let keys = generate_keypair();
        let claims = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                               "sub": "x", "tenant": "t", "scope": "fs:admin"})
            .to_string(),
        );
        let none = format!(
            "{}.{claims}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#)
        );
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&none)).await,
            INVALID_TOKEN
        );

        let hs = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                                "sub": "x", "tenant": "t", "scope": "fs:admin"}),
            &jsonwebtoken::EncodingKey::from_secret(b"secret"),
        )
        .unwrap();
        assert_eq!(
            rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&hs)).await,
            INVALID_TOKEN
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_hs256_secret_is_rejected_without_echoing_it() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let value = Err(std::env::VarError::NotUnicode(OsString::from_vec(
            b"do-not-print-me-\xff".to_vec(),
        )));
        let error = secret_from_var("MINDMOUNT_TEST_HS256_SECRET", value)
            .expect_err("a non-UTF-8 secret is rejected");
        let message = format!("{error:#} {error:?}");
        assert!(!message.contains("do-not-print-me"), "{message}");
        assert!(message.contains("not valid UTF-8"), "{message}");
    }

    /// The only test of the whole `Hs256Env` path (`load_issuer` -> `read_secret_env`): an
    /// error must go through the mapping above, so a secret is never echoed. Reading the
    /// environment needs no `set_var`; only `set_var` is unsafe.
    #[tokio::test]
    async fn an_unset_hs256_secret_env_is_named() {
        const UNSET: &str = "MINDMOUNT_TEST_UNSET_HS256_SECRET";
        let config = IssuerConfig {
            issuer: ISSUER.into(),
            audience: AUDIENCE.into(),
            keys: IssuerKeys::Hs256Env(UNSET.into()),
        };
        let error = load_issuer(&reqwest::Client::new(), &config)
            .await
            .err()
            .expect("an unset secret variable is rejected");
        let message = format!("{error:#}");
        assert!(message.contains(UNSET), "{message}");
        assert!(message.contains("is not set"), "{message}");
    }

    #[test]
    fn short_or_empty_hs256_secrets_are_rejected() {
        assert!(validate_hs256_secret("").is_err());
        assert!(validate_hs256_secret(&"s".repeat(MIN_HS256_SECRET_BYTES - 1)).is_err());
        assert!(validate_hs256_secret(&"s".repeat(MIN_HS256_SECRET_BYTES)).is_ok());
    }

    /// A JWKS endpoint whose key set the test replaces, counting how often it is fetched.
    struct JwksServer {
        url: String,
        keys: Arc<std::sync::Mutex<serde_json::Value>>,
        fetches: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl JwksServer {
        async fn start(keys: serde_json::Value) -> Self {
            let keys = Arc::new(std::sync::Mutex::new(keys));
            let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (served_keys, counter) = (Arc::clone(&keys), Arc::clone(&fetches));
            let app = axum::Router::new().route(
                "/jwks",
                axum::routing::get(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = served_keys.lock().unwrap().clone();
                    async move { axum::Json(body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/jwks", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self { url, keys, fetches }
        }

        fn serve(&self, keys: serde_json::Value) {
            *self.keys.lock().unwrap() = keys;
        }

        fn fetches(&self) -> usize {
            self.fetches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// An Ed25519 signing key published under `kid`.
    struct KidKey {
        kid: &'static str,
        signing: ed25519_dalek::SigningKey,
    }

    impl KidKey {
        fn new(kid: &'static str) -> Self {
            Self {
                kid,
                signing: ed25519_dalek::SigningKey::from_bytes(&rand::random()),
            }
        }

        fn jwk(&self) -> serde_json::Value {
            serde_json::json!({
                "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": self.kid,
                "x": URL_SAFE_NO_PAD.encode(self.signing.verifying_key().to_bytes()),
            })
        }

        fn token(&self) -> String {
            use ed25519_dalek::pkcs8::EncodePrivateKey;
            let der = self.signing.to_pkcs8_der().unwrap();
            let mut header = jsonwebtoken::Header::new(Algorithm::EdDSA);
            header.kid = Some(self.kid.to_owned());
            let claims = serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                                            "sub": "x", "tenant": "t", "scope": "fs:read"});
            jsonwebtoken::encode(
                &header,
                &claims,
                &jsonwebtoken::EncodingKey::from_ed_der(der.as_bytes()),
            )
            .unwrap()
        }
    }

    fn key_set(keys: &[&KidKey]) -> serde_json::Value {
        serde_json::json!({ "keys": keys.iter().map(|key| key.jwk()).collect::<Vec<_>>() })
    }

    #[test]
    #[expect(
        clippy::unchecked_time_subtraction,
        reason = "start + interval - 1 ms cannot go below start"
    )]
    fn an_on_demand_fetch_is_due_once_per_interval() {
        let start = Instant::now();
        assert!(on_demand_fetch_due(None, start));
        assert!(!on_demand_fetch_due(Some(start), start));
        assert!(!on_demand_fetch_due(
            Some(start),
            start + JWKS_ON_DEMAND_INTERVAL - Duration::from_millis(1)
        ));
        assert!(on_demand_fetch_due(
            Some(start),
            start + JWKS_ON_DEMAND_INTERVAL
        ));
    }

    fn jwks_config(url: &str) -> AuthConfig {
        AuthConfig {
            mode: AuthMode::Jwt,
            issuers: vec![IssuerConfig {
                issuer: ISSUER.into(),
                audience: AUDIENCE.into(),
                keys: IssuerKeys::Jwks(url.parse().unwrap()),
            }],
            allow_hs256: false,
        }
    }

    /// A token whose key is already known failed on its claims (here the audience), not for a
    /// missing key: verifying it again cannot change the answer.
    #[tokio::test]
    async fn a_rejected_token_with_a_known_kid_is_verified_once() {
        let key = KidKey::new("a");
        let server = JwksServer::start(key_set(&[&key])).await;
        let mut config = jwks_config(&server.url);
        config.issuers[0].audience = "someone-else".into();
        let authenticator = JwtAuthenticator::from_config(&config).await.unwrap();
        let before = VERIFICATIONS.with(std::cell::Cell::get);
        assert!(
            authenticator
                .authenticate(&bearer(&key.token()))
                .await
                .is_err()
        );
        assert_eq!(VERIFICATIONS.with(std::cell::Cell::get) - before, 1);
        assert_eq!(server.fetches(), 1, "only the startup fetch");
    }

    /// Requests that arrive together with a rotated-in key share one fetch, and each is
    /// accepted once the key is there, instead of all but the first being turned away.
    #[tokio::test]
    async fn concurrent_requests_with_a_new_kid_share_one_fetch() {
        let (first, rotated) = (KidKey::new("a"), KidKey::new("b"));
        let server = JwksServer::start(key_set(&[&first])).await;
        let authenticator = JwtAuthenticator::from_config(&jwks_config(&server.url))
            .await
            .unwrap();
        server.serve(key_set(&[&first, &rotated]));

        let (one, two, three) = (
            bearer(&rotated.token()),
            bearer(&rotated.token()),
            bearer(&rotated.token()),
        );
        let (one, two, three) = tokio::join!(
            authenticator.authenticate(&one),
            authenticator.authenticate(&two),
            authenticator.authenticate(&three),
        );
        assert!(one.is_ok() && two.is_ok() && three.is_ok());
        assert_eq!(
            server.fetches(),
            2,
            "the startup fetch and one shared refetch"
        );
    }

    #[tokio::test]
    async fn an_unknown_kid_refetches_the_jwks_at_most_once_per_interval() {
        let (first, rotated, later) = (KidKey::new("a"), KidKey::new("b"), KidKey::new("c"));
        let server = JwksServer::start(key_set(&[&first])).await;
        let authenticator = JwtAuthenticator::from_config(&jwks_config(&server.url))
            .await
            .unwrap();
        assert_eq!(server.fetches(), 1, "the startup fetch");
        assert!(
            authenticator
                .authenticate(&bearer(&first.token()))
                .await
                .is_ok()
        );
        assert_eq!(server.fetches(), 1, "a known kid needs no fetch");

        server.serve(key_set(&[&first, &rotated]));
        assert!(
            authenticator
                .authenticate(&bearer(&rotated.token()))
                .await
                .is_ok(),
            "a rotated-in key is fetched on demand"
        );
        assert_eq!(server.fetches(), 2);

        server.serve(key_set(&[&first, &rotated, &later]));
        assert_eq!(
            rejection(&authenticator, &bearer(&later.token())).await,
            INVALID_TOKEN,
            "a second unknown kid within the interval does not refetch"
        );
        assert_eq!(server.fetches(), 2);
        assert!(
            authenticator
                .authenticate(&bearer(&first.token()))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn rejects_a_blank_padded_or_oversized_tenant_claim() {
        let keys = generate_keypair();
        for tenant in [
            String::new(),
            "   ".into(),
            " acme".into(),
            "acme ".into(),
            "t".repeat(256),
        ] {
            let mut claims = request(now() + 300);
            claims.tenant = tenant;
            let token = mint_token(&keys.private_pem, &claims).unwrap();
            assert_eq!(
                rejection(&authenticator(&keys.public_pem, AUDIENCE), &bearer(&token)).await,
                "token has an invalid tenant claim"
            );
        }
    }

    /// A valid token for `user_1` with `extra` claims added or replaced.
    fn token_with(private_pem: &str, extra: serde_json::Value) -> String {
        let mut claims = serde_json::json!({
            "iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
            "sub": "user_1", "tenant": "acme", "scope": "fs:read",
        });
        for (key, value) in extra.as_object().unwrap() {
            claims[key] = value.clone();
        }
        let key = jsonwebtoken::EncodingKey::from_ed_pem(private_pem.as_bytes()).unwrap();
        jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::EdDSA), &claims, &key).unwrap()
    }

    #[tokio::test]
    async fn act_and_sub_claims_are_checked() {
        const INVALID_SUB: &str = "token has an invalid sub claim: ";
        const INVALID_ACT: &str = "token has an invalid act claim: ";
        let keys = generate_keypair();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        for (claims, prefix, value) in [
            (serde_json::json!({"sub": ""}), INVALID_SUB, ""),
            (serde_json::json!({"act": {"sub": " x"}}), INVALID_ACT, " x"),
            (
                serde_json::json!({"act": "claude-code"}),
                INVALID_ACT,
                "claude-code",
            ),
            (serde_json::json!({"act": 7}), INVALID_ACT, "7"),
            (serde_json::json!({"act": ["x"]}), INVALID_ACT, "x"),
            (serde_json::json!({"act": {}}), INVALID_ACT, ""),
            (serde_json::json!({"act": {"sub": 7}}), INVALID_ACT, "7"),
            (
                serde_json::json!({"act": {"sub": "a\u{7}b"}}),
                INVALID_ACT,
                "a\u{7}b",
            ),
        ] {
            let token = token_with(&keys.private_pem, claims.clone());
            let message = rejection(&auth, &bearer(&token)).await;
            assert!(message.starts_with(prefix), "{claims}: {message}");
            if !value.is_empty() {
                assert!(!message.contains(value), "{claims}: {message}");
            }
        }

        for (claims, actor) in [
            (serde_json::json!({}), "user_1"),
            (serde_json::json!({"act": null}), "user_1"),
            (
                serde_json::json!({"act": {"sub": "claude-code", "act": {"sub": "x"}, "iss": "y"}}),
                "claude-code",
            ),
            (
                serde_json::json!({"sub": "alice", "act": {"sub": "alice"}}),
                "alice",
            ),
        ] {
            let token = token_with(&keys.private_pem, claims.clone());
            let identity = auth.authenticate(&bearer(&token)).await.unwrap();
            assert_eq!(identity.actor, actor, "{claims}");
        }
    }

    #[tokio::test]
    async fn refused_sub_and_act_are_not_logged() {
        let keys = generate_keypair();
        let auth = authenticator(&keys.public_pem, AUDIENCE);
        for claims in [
            serde_json::json!({"act": {"sub": "secret-name\u{7}"}}),
            serde_json::json!({"sub": "secret-name\u{7}"}),
        ] {
            let headers = bearer(&token_with(&keys.private_pem, claims.clone()));
            let (result, log) = capture_logs_async(auth.authenticate(&headers)).await;
            assert!(result.is_err(), "{claims}");
            assert!(!log.contains("secret-name"), "{claims}: {log}");
        }
    }

    const P256_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEK0xOVLAw7bUs4Cy3fyK5bNcQxoJ2
QPLLAkzK0Zpr7sHVzNIJwv5zRpaKjp802/tqpgLq1KRbY/d5aahN4breTA==
-----END PUBLIC KEY-----
";
    const P384_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MHYwEAYHKoZIzj0CAQYFK4EEACIDYgAElYbk18bIZARYeUlSOnOyTWGqtXJVOASv
odixQKJMkYci0+TRt1s4CHH0g8Z6h/+34dNYzDKc5Z9YerqJEZBtbMSrWNCg3r51
8sWoAkN4yjZOEcamMKdtuIHo0Cs+6eyB
-----END PUBLIC KEY-----
";
    /// The P-384 key above as JWK coordinates.
    const P384_X: &str = "lYbk18bIZARYeUlSOnOyTWGqtXJVOASvodixQKJMkYci0-TRt1s4CHH0g8Z6h_-3";
    const P384_Y: &str = "4dNYzDKc5Z9YerqJEZBtbMSrWNCg3r518sWoAkN4yjZOEcamMKdtuIHo0Cs-6eyB";

    #[test]
    fn an_ec_pem_on_another_curve_is_refused() {
        assert_eq!(
            pem_key(P256_PUBLIC_PEM).unwrap().algorithm,
            Algorithm::ES256
        );
        let error = pem_key(P384_PUBLIC_PEM)
            .err()
            .expect("a P-384 key is refused");
        assert!(format!("{error:#}").contains("P-256"), "{error:#}");
    }

    #[test]
    fn a_p256_pem_with_comments_extra_blocks_or_crlf_loads() {
        let noisy = format!(
            "# issuer key, rotated 2026-11\n{P256_PUBLIC_PEM}-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
        );
        assert_eq!(pem_key(&noisy).unwrap().algorithm, Algorithm::ES256);
        let crlf = P256_PUBLIC_PEM.replace('\n', "\r\n");
        assert_eq!(pem_key(&crlf).unwrap().algorithm, Algorithm::ES256);
    }

    #[test]
    fn a_jwk_on_another_curve_is_skipped() {
        for alg in [None, Some("ES256")] {
            let mut jwk = serde_json::json!({"kty": "EC", "crv": "P-384", "kid": "p384", "x": P384_X, "y": P384_Y});
            if let Some(alg) = alg {
                jwk["alg"] = alg.into();
            }
            let set: JwkSet = serde_json::from_value(serde_json::json!({"keys": [jwk]})).unwrap();
            assert!(jwks_keys(&set).is_empty(), "alg {alg:?}");
        }
    }
}
