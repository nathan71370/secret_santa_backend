//! OpenID Connect relying party: discovery, authorization request (code flow
//! with PKCE), code exchange, token renewal, ID-token validation, and the
//! mapping of claims to the identity this application works with.
//!
//! Protocol work is done by the `openidconnect` crate. Every ID token goes
//! through its verifier: signature against the provider's keys, issuer,
//! audience, expiry, and the nonce of the sign-in it answers.

use crate::{clock::Clock, config::OidcConfig};
use chrono::{DateTime, Duration, Utc};
use openidconnect::{
    AdditionalClaims, AuthenticationFlow, AuthorizationCode, Client, ClientId, ClientSecret,
    CsrfToken, EmptyExtraTokenFields, EndpointMaybeSet, EndpointNotSet, EndpointSet, IdToken,
    IdTokenClaims, IdTokenFields, IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge,
    PkceCodeVerifier, ProviderMetadataWithLogout, RedirectUrl, RefreshToken, RequestTokenError,
    Scope, StandardErrorResponse, StandardTokenResponse, TokenResponse,
    core::{
        CoreAuthDisplay, CoreAuthPrompt, CoreErrorResponseType, CoreGenderClaim, CoreJsonWebKey,
        CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm, CoreResponseType,
        CoreRevocableToken, CoreRevocationErrorResponse, CoreTokenIntrospectionResponse,
        CoreTokenType,
    },
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};
use tokio::sync::RwLock;
use url::Url;

/// Claims beyond the standard ones. `groups` is read leniently: a missing
/// claim, or one that is not a list of strings, grants nothing.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExtraClaims {
    #[serde(default)]
    groups: serde_json::Value,
}

impl AdditionalClaims for ExtraClaims {}

impl ExtraClaims {
    fn has_group(&self, wanted: &str) -> bool {
        self.groups
            .as_array()
            .is_some_and(|groups| groups.iter().any(|g| g.as_str() == Some(wanted)))
    }
}

type Token = IdToken<
    ExtraClaims,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;
type Claims = IdTokenClaims<ExtraClaims, CoreGenderClaim>;
type Tokens = StandardTokenResponse<
    IdTokenFields<
        ExtraClaims,
        EmptyExtraTokenFields,
        CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    >,
    CoreTokenType,
>;
/// The crate's `CoreClient`, with our extra claims: authorization endpoint
/// known, token endpoint as published by the provider.
type RpClient = Client<
    ExtraClaims,
    CoreAuthDisplay,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJsonWebKey,
    CoreAuthPrompt,
    StandardErrorResponse<CoreErrorResponseType>,
    Tokens,
    CoreTokenIntrospectionResponse,
    CoreRevocableToken,
    CoreRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// Who the provider says is signed in, in this application's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The `sub` claim: the account number, as canonical decimal digits.
    pub sub: String,
    pub email: String,
    pub name: String,
    /// Absolute URL of the profile picture.
    pub picture: Option<String>,
    pub is_admin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: String,
    pub access_expires_at: DateTime<Utc>,
}

/// What `/auth/login` hands to the browser and `/auth/callback` gets back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    #[serde(rename = "s")]
    pub state: String,
    #[serde(rename = "n")]
    pub nonce: String,
    #[serde(rename = "v")]
    pub verifier: String,
    #[serde(rename = "x")]
    pub next: String,
}

/// Why the identity in a valid ID token is not usable here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `sub` is not a canonical positive integer: this application's data is
    /// keyed by that number.
    Subject,
    MissingEmail,
    UnverifiedEmail,
    MissingName,
}

#[derive(Debug, thiserror::Error)]
pub enum OidcError {
    /// Discovery or the token endpoint could not be reached, or answered
    /// something that is not a verdict.
    #[error("identity provider unavailable: {0}")]
    Unavailable(String),
    /// The provider refused the authorization code.
    #[error("authorization code refused: {0}")]
    CodeRefused(String),
    /// No ID token, or one that failed validation.
    #[error("invalid ID token: {0}")]
    InvalidToken(String),
    #[error("identity refused: {0:?}")]
    Refused(Refusal),
}

#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    /// `invalid_grant`: the session ended at the provider, or access to this
    /// application was withdrawn. Also: a renewed ID token that fails
    /// validation or names someone else.
    #[error("refresh refused: {0}")]
    Ended(String),
    #[error("identity provider unavailable: {0}")]
    Unavailable(String),
}

pub struct Refreshed {
    pub access_token: String,
    /// `None`: the provider did not rotate, the previous one stays valid.
    pub refresh_token: Option<String>,
    pub access_expires_at: DateTime<Utc>,
    /// Present when the provider returned a new ID token.
    pub identity: Option<(Identity, String)>,
}

struct Provider {
    client: RpClient,
    end_session: Option<Url>,
    discovered_at: Instant,
}

/// Lifetime assumed for an access token when the provider does not say.
const DEFAULT_ACCESS_LIFETIME: Duration = Duration::seconds(300);
/// A signature failure triggers one key reload, at most this often.
const KEY_RELOAD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

pub struct Oidc {
    config: OidcConfig,
    redirect_uri: String,
    post_logout_redirect_uri: String,
    http: reqwest::Client,
    clock: Arc<dyn Clock>,
    /// Filled by the first successful discovery; never by a failed one.
    provider: RwLock<Option<Arc<Provider>>>,
}

fn describe(e: impl std::error::Error) -> String {
    // Walk the sources: the top-level message alone ("Request failed") says
    // nothing. Token endpoint bodies are not part of any of these messages.
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    text
}

impl Oidc {
    pub fn new(config: OidcConfig, app_url: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            redirect_uri: format!("{app_url}/auth/callback"),
            post_logout_redirect_uri: format!("{app_url}/"),
            config,
            // Redirects are never followed: a token endpoint that redirects
            // is an error, not somewhere to send the client secret.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .expect("client HTTP"),
            clock,
            provider: RwLock::new(None),
        }
    }

    pub fn issuer(&self) -> &str {
        &self.config.issuer
    }

    /// Fetches the provider metadata and keys if that was not done yet.
    pub async fn discover(&self) -> Result<(), OidcError> {
        self.provider().await.map(|_| ())
    }

    async fn provider(&self) -> Result<Arc<Provider>, OidcError> {
        if let Some(p) = self.provider.read().await.as_ref() {
            return Ok(p.clone());
        }
        let mut slot = self.provider.write().await;
        if let Some(p) = slot.as_ref() {
            return Ok(p.clone());
        }
        let fresh = Arc::new(self.fetch_provider().await?);
        *slot = Some(fresh.clone());
        Ok(fresh)
    }

    /// Fetches metadata and keys again after a signature failure (the
    /// provider may have rotated its keys), unless that was just done.
    async fn reload_keys(&self, stale: &Arc<Provider>) -> Option<Arc<Provider>> {
        let mut slot = self.provider.write().await;
        match slot.as_ref() {
            // Someone else reloaded meanwhile: use theirs.
            Some(current) if !Arc::ptr_eq(current, stale) => return Some(current.clone()),
            Some(current) if current.discovered_at.elapsed() < KEY_RELOAD_INTERVAL => return None,
            _ => {}
        }
        let fresh = Arc::new(self.fetch_provider().await.ok()?);
        *slot = Some(fresh.clone());
        Some(fresh)
    }

    async fn fetch_provider(&self) -> Result<Provider, OidcError> {
        let issuer = IssuerUrl::new(self.config.issuer.clone())
            .map_err(|e| OidcError::Unavailable(format!("OIDC_ISSUER: {e}")))?;
        let redirect = RedirectUrl::new(self.redirect_uri.clone())
            .map_err(|e| OidcError::Unavailable(format!("redirect URI: {e}")))?;
        // The crate checks that the document names this very issuer.
        let metadata = ProviderMetadataWithLogout::discover_async(issuer, &self.http)
            .await
            .map_err(|e| OidcError::Unavailable(format!("discovery: {}", describe(e))))?;
        let end_session = metadata
            .additional_metadata()
            .end_session_endpoint
            .as_ref()
            .map(|u| u.url().clone());
        // Client authentication at the token endpoint is the crate's default:
        // HTTP Basic (`client_secret_basic`).
        let client = RpClient::from_provider_metadata(
            metadata,
            ClientId::new(self.config.client_id.clone()),
            Some(ClientSecret::new(self.config.client_secret.clone())),
        )
        .set_redirect_uri(redirect);
        Ok(Provider {
            client,
            end_session,
            discovered_at: Instant::now(),
        })
    }

    /// The authorization request for a new sign-in, and the transaction the
    /// callback will need.
    pub async fn authorize(&self, next: String) -> Result<(Url, Transaction), OidcError> {
        let provider = self.provider().await?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = provider.client.authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        );
        // The crate adds `openid` itself.
        for scope in self.config.scopes.iter().filter(|s| *s != "openid") {
            request = request.add_scope(Scope::new(scope.clone()));
        }
        let (url, state, nonce) = request.set_pkce_challenge(challenge).url();
        Ok((
            url,
            Transaction {
                state: state.secret().clone(),
                nonce: nonce.secret().clone(),
                verifier: verifier.secret().clone(),
                next,
            },
        ))
    }

    /// Exchanges the authorization code and validates the ID token against
    /// the transaction's nonce.
    pub async fn exchange(
        &self,
        code: String,
        transaction: &Transaction,
    ) -> Result<(Identity, TokenSet), OidcError> {
        let provider = self.provider().await?;
        let request = provider
            .client
            .exchange_code(AuthorizationCode::new(code))
            .map_err(|e| OidcError::Unavailable(format!("token endpoint: {e}")))?
            .set_pkce_verifier(PkceCodeVerifier::new(transaction.verifier.clone()));
        let tokens = match request.request_async(&self.http).await {
            Ok(t) => t,
            Err(RequestTokenError::ServerResponse(e)) => {
                return Err(match e.error() {
                    CoreErrorResponseType::InvalidGrant => {
                        OidcError::CodeRefused(e.error().to_string())
                    }
                    other => OidcError::Unavailable(format!("token endpoint: {other}")),
                });
            }
            Err(e) => {
                return Err(OidcError::Unavailable(format!(
                    "token endpoint: {}",
                    describe(e)
                )));
            }
        };
        let id_token = tokens
            .id_token()
            .ok_or_else(|| OidcError::InvalidToken("no ID token in the response".into()))?;
        let nonce = Nonce::new(transaction.nonce.clone());
        let claims = self
            .verified(&provider, id_token, Some(&nonce))
            .await
            .map_err(OidcError::InvalidToken)?;
        let identity = self.identity(&claims).map_err(OidcError::Refused)?;
        Ok((
            identity,
            TokenSet {
                access_token: tokens.access_token().secret().clone(),
                refresh_token: tokens.refresh_token().map(|t| t.secret().clone()),
                id_token: id_token.to_string(),
                access_expires_at: self.access_expiry(&tokens),
            },
        ))
    }

    /// Renews the tokens of the session of account `sub`.
    pub async fn refresh(&self, refresh_token: &str, sub: &str) -> Result<Refreshed, RefreshError> {
        let provider = self
            .provider()
            .await
            .map_err(|e| RefreshError::Unavailable(e.to_string()))?;
        let refresh_token = RefreshToken::new(refresh_token.to_string());
        let request = provider
            .client
            .exchange_refresh_token(&refresh_token)
            .map_err(|e| RefreshError::Unavailable(format!("token endpoint: {e}")))?;
        let tokens = match request.request_async(&self.http).await {
            Ok(t) => t,
            Err(RequestTokenError::ServerResponse(e)) => {
                return Err(match e.error() {
                    CoreErrorResponseType::InvalidGrant => {
                        RefreshError::Ended("invalid_grant".into())
                    }
                    // invalid_client and the like: a fault of this
                    // installation, not a verdict on this session.
                    other => RefreshError::Unavailable(format!("token endpoint: {other}")),
                });
            }
            Err(e) => {
                return Err(RefreshError::Unavailable(format!(
                    "token endpoint: {}",
                    describe(e)
                )));
            }
        };
        let identity = match tokens.id_token() {
            None => None,
            Some(id_token) => {
                // A renewed ID token answers no authorization request: it
                // carries no nonce to compare. Everything else is checked.
                let claims = self
                    .verified(&provider, id_token, None)
                    .await
                    .map_err(|e| RefreshError::Ended(format!("renewed ID token: {e}")))?;
                let identity = self
                    .identity(&claims)
                    .map_err(|e| RefreshError::Ended(format!("renewed identity: {e:?}")))?;
                if identity.sub != sub {
                    return Err(RefreshError::Ended(
                        "renewed ID token names another account".into(),
                    ));
                }
                Some((identity, id_token.to_string()))
            }
        };
        Ok(Refreshed {
            access_token: tokens.access_token().secret().clone(),
            refresh_token: tokens.refresh_token().map(|t| t.secret().clone()),
            access_expires_at: self.access_expiry(&tokens),
            identity,
        })
    }

    /// Where to send the browser to end the provider's session, when the
    /// provider has an `end_session_endpoint` and is known.
    pub async fn end_session_url(&self, id_token: &str) -> Option<Url> {
        // Never blocks a sign-out on a discovery: what is known is used.
        let provider = self.provider.read().await.as_ref()?.clone();
        let mut url = provider.end_session.clone()?;
        url.query_pairs_mut()
            .append_pair("id_token_hint", id_token)
            .append_pair("post_logout_redirect_uri", &self.post_logout_redirect_uri);
        Some(url)
    }

    fn access_expiry(&self, tokens: &Tokens) -> DateTime<Utc> {
        let lifetime = tokens
            .expires_in()
            .and_then(|d| Duration::from_std(d).ok())
            .unwrap_or(DEFAULT_ACCESS_LIFETIME);
        self.clock.now() + lifetime
    }

    /// Signature, issuer, audience, expiry and nonce. One retry with freshly
    /// fetched keys when the signature does not verify.
    async fn verified(
        &self,
        provider: &Arc<Provider>,
        id_token: &Token,
        nonce: Option<&Nonce>,
    ) -> Result<Claims, String> {
        match self.verify_with(provider, id_token, nonce) {
            Ok(claims) => Ok(claims),
            Err(openidconnect::ClaimsVerificationError::SignatureVerification(e)) => {
                match self.reload_keys(provider).await {
                    Some(fresh) => self.verify_with(&fresh, id_token, nonce).map_err(describe),
                    None => Err(describe(e)),
                }
            }
            Err(e) => Err(describe(e)),
        }
    }

    fn verify_with(
        &self,
        provider: &Provider,
        id_token: &Token,
        nonce: Option<&Nonce>,
    ) -> Result<Claims, openidconnect::ClaimsVerificationError> {
        let clock = self.clock.clone();
        let verifier = provider
            .client
            .id_token_verifier()
            .set_time_fn(move || clock.now());
        let claims = match nonce {
            Some(expected) => id_token.claims(&verifier, expected),
            None => id_token.claims(&verifier, |_: Option<&Nonce>| Ok(())),
        }?;
        Ok(claims.clone())
    }

    fn identity(&self, claims: &Claims) -> Result<Identity, Refusal> {
        let sub = claims.subject().as_str();
        if !is_account_number(sub) {
            return Err(Refusal::Subject);
        }
        let email = claims
            .email()
            .map(|e| e.as_str().trim())
            .filter(|e| !e.is_empty())
            .ok_or(Refusal::MissingEmail)?;
        // Records imported from previous years are claimed by address: an
        // address the provider itself calls unverified cannot do that.
        if claims.email_verified() == Some(false) {
            return Err(Refusal::UnverifiedEmail);
        }
        let name = claims
            .name()
            .and_then(|n| n.get(None))
            .map(|n| n.as_str().trim())
            .filter(|n| !n.is_empty())
            .or_else(|| {
                claims
                    .preferred_username()
                    .map(|u| u.as_str().trim())
                    .filter(|u| !u.is_empty())
            })
            .ok_or(Refusal::MissingName)?;
        let picture = claims
            .picture()
            .and_then(|p| p.get(None))
            .map(|p| p.as_str().trim().to_string())
            .filter(|p| !p.is_empty());
        Ok(Identity {
            sub: sub.to_string(),
            email: email.to_string(),
            name: name.to_string(),
            picture,
            is_admin: claims
                .additional_claims()
                .has_group(&self.config.admin_group),
        })
    }
}

/// `^[1-9][0-9]{0,14}$`: canonical, positive, and well inside an `i64`.
pub fn is_account_number(sub: &str) -> bool {
    let bytes = sub.as_bytes();
    (1..=15).contains(&bytes.len()) && bytes[0] != b'0' && bytes.iter().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_numbers_are_canonical_positive_integers() {
        for ok in ["1", "7", "42", "999999999999999"] {
            assert!(is_account_number(ok), "{ok}");
        }
        for bad in [
            "",
            "0",
            "07",
            "-1",
            "+1",
            "1.0",
            " 1",
            "1 ",
            "1e3",
            "١٢٣",
            "1000000000000000",
            "abc",
        ] {
            assert!(!is_account_number(bad), "{bad:?}");
        }
    }

    #[test]
    fn groups_are_read_leniently() {
        let claims = |v: serde_json::Value| serde_json::from_value::<ExtraClaims>(v).unwrap();
        assert!(claims(serde_json::json!({ "groups": ["potes", "admin"] })).has_group("admin"));
        assert!(!claims(serde_json::json!({ "groups": ["potes"] })).has_group("admin"));
        assert!(!claims(serde_json::json!({ "groups": ["administrateurs"] })).has_group("admin"));
        assert!(!claims(serde_json::json!({})).has_group("admin"));
        assert!(!claims(serde_json::json!({ "groups": "admin" })).has_group("admin"));
        assert!(!claims(serde_json::json!({ "groups": null })).has_group("admin"));
        assert!(!claims(serde_json::json!({ "groups": [1, true] })).has_group("admin"));
    }
}
