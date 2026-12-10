//! Identity. Two halves, two proofs:
//!
//! - the session: OpenID Connect. This application is the relying party; the
//!   session lives in its own database (`sessions.rs`), the provider is only
//!   called to sign in and to renew tokens (`oidc.rs`);
//! - l'annuaire (comptes et adresses) : un jeton de service propre à cette
//!   application (`AUTH_DIRECTORY_TOKEN`), présenté à limperiam-auth par le
//!   réseau Docker interne. La session n'y joue aucun rôle — c'est donc à
//!   l'appelant de vérifier que la personne est admin.

use crate::{config::DevUser, sessions::OidcSessions};
use async_trait::async_trait;
use reqwest::{StatusCode, header::AUTHORIZATION};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoSession {
    pub user_id: i64,
    pub email: String,
    pub pseudo: String,
    pub is_admin: bool,
    /// Photo de profil, relative à l'origine publique du SSO (`/avatars/3.jpg`).
    #[serde(default)]
    pub avatar_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SsoUser {
    pub user_id: i64,
    pub email: String,
    pub pseudo: String,
    #[serde(default)]
    pub avatar_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("service d'identité indisponible : {0}")]
    Unavailable(String),
    /// Le SSO a refusé le jeton d'annuaire (différent du sien, désactivé chez
    /// lui) : une erreur de configuration, pas un refus de la personne.
    #[error("jeton d'annuaire refusé par le service d'identité")]
    Forbidden,
    /// `AUTH_DIRECTORY_TOKEN` n'est pas défini : l'annuaire est illisible.
    #[error("AUTH_DIRECTORY_TOKEN n'est pas défini")]
    DirectoryNotConfigured,
}

#[async_trait]
pub trait AuthClient: Send + Sync {
    /// `Ok(None)` : pas de session valide pour ce jeton. `Err` : the session
    /// exists but could not be renewed right now (provider unreachable).
    async fn session(&self, token: &str) -> Result<Option<SsoSession>, AuthError>;
    /// Comptes actifs ayant accès à `app`, adresses comprises. Lu avec le
    /// jeton de service, quelle que soit la personne connectée : à n'appeler
    /// que derrière le contrôle d'admin de l'application (`AdminUser`).
    async fn list_users(&self, app: &str) -> Result<Vec<SsoUser>, AuthError>;
}

/// The directory of limperiam-auth, read with the service token.
pub struct DirectoryClient {
    http: reqwest::Client,
    base_url: String,
    directory_token: Option<String>,
}

impl DirectoryClient {
    pub fn new(base_url: impl Into<String>, directory_token: Option<String>) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("client HTTP"),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            directory_token,
        }
    }
}

fn unavailable(e: impl std::fmt::Display) -> AuthError {
    AuthError::Unavailable(e.to_string())
}

impl DirectoryClient {
    pub async fn list_users(&self, app: &str) -> Result<Vec<SsoUser>, AuthError> {
        // Sans jeton, pas d'appel du tout : le SSO ne répond plus à un cookie
        // relayé sur cette route.
        let token = self
            .directory_token
            .as_deref()
            .ok_or(AuthError::DirectoryNotConfigured)?;
        #[derive(Deserialize)]
        struct Body {
            users: Vec<SsoUser>,
        }
        let res = self
            .http
            .get(format!("{}/api/admin/users", self.base_url))
            .query(&[("app", app)])
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await
            .map_err(unavailable)?;
        match res.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AuthError::Forbidden),
            status if status.is_success() => {
                Ok(res.json::<Body>().await.map_err(unavailable)?.users)
            }
            status => Err(unavailable(format!("statut {status}"))),
        }
    }
}

/// Production client: OpenID Connect sessions + the directory.
pub struct OidcAuthClient {
    sessions: Arc<OidcSessions>,
    directory: DirectoryClient,
}

impl OidcAuthClient {
    pub fn new(sessions: Arc<OidcSessions>, directory: DirectoryClient) -> Self {
        Self {
            sessions,
            directory,
        }
    }
}

#[async_trait]
impl AuthClient for OidcAuthClient {
    async fn session(&self, token: &str) -> Result<Option<SsoSession>, AuthError> {
        self.sessions.resolve(token).await
    }

    async fn list_users(&self, app: &str) -> Result<Vec<SsoUser>, AuthError> {
        self.directory.list_users(app).await
    }
}

/// Développement local uniquement (`AUTH_DEV_USER`, refusé hors
/// `APP_ENV=development` par la configuration).
pub struct DevAuthClient {
    user: DevUser,
}

impl DevAuthClient {
    pub fn new(user: DevUser) -> Self {
        Self { user }
    }
}

#[async_trait]
impl AuthClient for DevAuthClient {
    async fn session(&self, _token: &str) -> Result<Option<SsoSession>, AuthError> {
        Ok(Some(SsoSession {
            user_id: 1,
            email: self.user.email.clone(),
            pseudo: self.user.pseudo.clone(),
            is_admin: self.user.is_admin,
            avatar_path: None,
        }))
    }

    async fn list_users(&self, _app: &str) -> Result<Vec<SsoUser>, AuthError> {
        Ok(vec![SsoUser {
            user_id: 1,
            email: self.user.email.clone(),
            pseudo: self.user.pseudo.clone(),
            avatar_path: None,
        }])
    }
}
