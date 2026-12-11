//! Server-side sessions of the OpenID Connect sign-in.
//!
//! The cookie carries a random 256-bit identifier; the `sessions` table keeps
//! its SHA-256 only, next to the identity read from the ID token and the
//! tokens needed to renew the session and to end it at the provider.
//!
//! Renewal is what makes a disabled account or a withdrawn access take
//! effect: once the access token has expired (five minutes at this provider),
//! the next request must obtain a new one with the refresh token.

use crate::{
    auth::{AuthError, SsoSession},
    clock::Clock,
    oidc::{Identity, Oidc, RefreshError, TokenSet},
};
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// A session ends this long after sign-in, renewed or not.
pub const SESSION_LIFETIME: Duration = Duration::days(30);

#[derive(sqlx::FromRow)]
struct Row {
    sub: String,
    email: String,
    name: String,
    picture: Option<String>,
    is_admin: bool,
    refresh_token: Option<String>,
    access_expires_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

const ROW: &str =
    "sub, email, name, picture, is_admin, refresh_token, access_expires_at, expires_at";

pub struct OidcSessions {
    pool: SqlitePool,
    clock: Arc<dyn Clock>,
    oidc: Arc<Oidc>,
    /// Origin that serves profile pictures (`AUTH_PUBLIC_URL`).
    avatar_base: String,
    /// One lock per session being renewed, keyed by identifier hash. The
    /// provider rotates refresh tokens and tolerates the previous one for a
    /// few seconds only: concurrent requests of a session must share a
    /// single refresh, the others wait and read its result.
    renewing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn unavailable(e: sqlx::Error) -> AuthError {
    AuthError::Unavailable(format!("sessions: {e}"))
}

/// The `picture` claim is an absolute URL; players keep a path relative to
/// the origin that serves pictures, as the directory gives it. A picture
/// hosted anywhere else is not kept: browsers of other players would load it.
pub fn avatar_path(avatar_base: &str, picture: Option<&str>) -> Option<String> {
    let base = avatar_base.trim_end_matches('/');
    let path = picture?.trim().strip_prefix(base)?;
    (path.starts_with('/') && !path.starts_with("//") && !path.contains('\\'))
        .then(|| path.to_string())
}

impl OidcSessions {
    pub fn new(
        pool: SqlitePool,
        clock: Arc<dyn Clock>,
        oidc: Arc<Oidc>,
        avatar_base: String,
    ) -> Self {
        Self {
            pool,
            clock,
            oidc,
            avatar_base,
            renewing: Mutex::new(HashMap::new()),
        }
    }

    pub fn oidc(&self) -> &Oidc {
        &self.oidc
    }

    /// Opens a session and returns the value of its cookie.
    pub async fn create(
        &self,
        identity: &Identity,
        tokens: &TokenSet,
    ) -> Result<String, sqlx::Error> {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let now = self.clock.now();
        // Every sign-in is also the occasion to drop what has expired.
        self.sweep().await?;
        sqlx::query(
            "INSERT INTO sessions (id_hash, sub, email, name, picture, is_admin, access_token,
                 refresh_token, id_token, access_expires_at, expires_at, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(hash(&token))
        .bind(&identity.sub)
        .bind(&identity.email)
        .bind(&identity.name)
        .bind(&identity.picture)
        .bind(identity.is_admin)
        .bind(&tokens.access_token)
        .bind(&tokens.refresh_token)
        .bind(&tokens.id_token)
        .bind(tokens.access_expires_at)
        .bind(now + SESSION_LIFETIME)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(token)
    }

    /// Ends the session of this cookie value. Returns its ID token, to tell
    /// the provider whose session ends.
    pub async fn end(&self, token: &str) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("DELETE FROM sessions WHERE id_hash = ? RETURNING id_token")
            .bind(hash(token))
            .fetch_optional(&self.pool)
            .await
    }

    /// Deletes expired sessions; returns how many.
    pub async fn sweep(&self) -> Result<u64, sqlx::Error> {
        Ok(sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(self.clock.now())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    async fn load(&self, id_hash: &str) -> Result<Option<Row>, AuthError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {ROW} FROM sessions WHERE id_hash = ?"
        )))
        .bind(id_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)
    }

    async fn delete(&self, id_hash: &str) -> Result<(), AuthError> {
        sqlx::query("DELETE FROM sessions WHERE id_hash = ?")
            .bind(id_hash)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(unavailable)
    }

    fn session(&self, row: Row) -> Option<SsoSession> {
        // Checked at sign-in; a row that does not parse is not a session.
        let user_id = row.sub.parse().ok()?;
        Some(SsoSession {
            user_id,
            email: row.email,
            pseudo: row.name,
            is_admin: row.is_admin,
            avatar_path: avatar_path(&self.avatar_base, row.picture.as_deref()),
        })
    }

    /// The session behind a cookie value. `Ok(None)`: signed out (unknown,
    /// expired, or ended at the provider). `Err`: the session exists but the
    /// provider could not be asked to renew it.
    pub async fn resolve(&self, token: &str) -> Result<Option<SsoSession>, AuthError> {
        let id_hash = hash(token);
        let Some(row) = self.load(&id_hash).await? else {
            return Ok(None);
        };
        let now = self.clock.now();
        if row.expires_at <= now {
            self.delete(&id_hash).await?;
            return Ok(None);
        }
        if row.access_expires_at > now {
            return Ok(self.session(row));
        }

        let lock = self
            .renewing
            .lock()
            .unwrap()
            .entry(id_hash.clone())
            .or_default()
            .clone();
        let result = {
            let _turn = lock.lock().await;
            self.renew(&id_hash).await
        };
        // Forget the lock once nobody else holds it. Counted under the map's
        // mutex, where every clone is taken: 2 = the map's and ours.
        {
            let mut renewing = self.renewing.lock().unwrap();
            if Arc::strong_count(&lock) <= 2 {
                renewing.remove(&id_hash);
            }
        }
        result
    }

    /// Runs with the session's lock held.
    async fn renew(&self, id_hash: &str) -> Result<Option<SsoSession>, AuthError> {
        // Read again: whoever held the lock before us may have renewed, or
        // ended, this session.
        let Some(row) = self.load(id_hash).await? else {
            return Ok(None);
        };
        let now = self.clock.now();
        if row.expires_at <= now {
            self.delete(id_hash).await?;
            return Ok(None);
        }
        if row.access_expires_at > now {
            return Ok(self.session(row));
        }
        let Some(refresh_token) = row.refresh_token.clone() else {
            // Nothing to renew with: the session ends with its access token.
            self.delete(id_hash).await?;
            return Ok(None);
        };

        let renewed = match self.oidc.refresh(&refresh_token, &row.sub).await {
            Ok(r) => r,
            Err(RefreshError::Ended(reason)) => {
                tracing::info!(sub = %row.sub, %reason, "session ended at the provider");
                self.delete(id_hash).await?;
                return Ok(None);
            }
            Err(RefreshError::Unavailable(detail)) => {
                return Err(AuthError::Unavailable(detail));
            }
        };

        let refresh_token = renewed.refresh_token.unwrap_or(refresh_token);
        match &renewed.identity {
            Some((identity, id_token)) => sqlx::query(
                "UPDATE sessions SET access_token = ?, refresh_token = ?, access_expires_at = ?,
                         id_token = ?, email = ?, name = ?, picture = ?, is_admin = ?
                     WHERE id_hash = ?",
            )
            .bind(&renewed.access_token)
            .bind(&refresh_token)
            .bind(renewed.access_expires_at)
            .bind(id_token)
            .bind(&identity.email)
            .bind(&identity.name)
            .bind(&identity.picture)
            .bind(identity.is_admin)
            .bind(id_hash)
            .execute(&self.pool)
            .await,
            None => {
                sqlx::query(
                    "UPDATE sessions SET access_token = ?, refresh_token = ?, access_expires_at = ?
                     WHERE id_hash = ?",
                )
                .bind(&renewed.access_token)
                .bind(&refresh_token)
                .bind(renewed.access_expires_at)
                .bind(id_hash)
                .execute(&self.pool)
                .await
            }
        }
        .map_err(unavailable)?;

        Ok(match self.load(id_hash).await? {
            Some(row) => self.session(row),
            None => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_kept_only_on_the_avatar_origin() {
        let base = "https://auth.test/";
        assert_eq!(
            avatar_path(base, Some("https://auth.test/avatars/3.jpg")).as_deref(),
            Some("/avatars/3.jpg")
        );
        for foreign in [
            "https://evil.test/avatars/3.jpg",
            "https://auth.test.evil.test/avatars/3.jpg",
            "https://auth.test",
            "https://auth.test//evil.test/x.jpg",
            "https://auth.test/\\evil.test",
            "http://auth.test/avatars/3.jpg",
            "/avatars/3.jpg",
            "",
        ] {
            assert_eq!(avatar_path(base, Some(foreign)), None, "{foreign}");
        }
        assert_eq!(avatar_path(base, None), None);
    }
}
