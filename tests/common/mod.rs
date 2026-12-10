#![allow(dead_code)]

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use secret_santa::{
    auth::{AuthClient, AuthError, DirectoryClient, OidcAuthClient, SsoSession, SsoUser},
    clock::{Clock, ManualClock},
    config::{Config, OidcConfig},
    db,
    mail::{Mail, MailError, Mailer},
    oidc::Oidc,
    routes,
    sessions::OidcSessions,
    state::AppState,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::task::TaskTracker;
use tower::ServiceExt;

pub const ORIGIN: &str = "https://santa.test";
/// Session cookie of an https origin.
pub const COOKIE: &str = "__Host-santa_session";
pub const OIDC_CLIENT_ID: &str = "santa";
pub const OIDC_CLIENT_SECRET: &str = "s3cret-de-test";

#[derive(Default)]
pub struct FakeAuth {
    pub sessions: Mutex<HashMap<String, SsoSession>>,
    pub users: Mutex<Vec<SsoUser>>,
    pub down: AtomicBool,
    /// Annuaire seul indisponible, les sessions répondent.
    pub directory_down: AtomicBool,
    /// Comme un serveur sans `AUTH_DIRECTORY_TOKEN`.
    pub directory_unconfigured: AtomicBool,
    /// Nombre de lectures de l'annuaire.
    pub directory_reads: AtomicUsize,
}

#[async_trait]
impl AuthClient for FakeAuth {
    async fn session(&self, token: &str) -> Result<Option<SsoSession>, AuthError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(AuthError::Unavailable("panne simulée".into()));
        }
        Ok(self.sessions.lock().unwrap().get(token).cloned())
    }

    // Comme le vrai client : le jeton de service ouvre l'annuaire quelle que
    // soit la personne connectée. C'est aux routes de garder l'appel derrière
    // leur contrôle d'admin — `directory_reads` permet de le vérifier.
    async fn list_users(&self, _app: &str) -> Result<Vec<SsoUser>, AuthError> {
        self.directory_reads.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) || self.directory_down.load(Ordering::SeqCst) {
            return Err(AuthError::Unavailable("panne simulée".into()));
        }
        if self.directory_unconfigured.load(Ordering::SeqCst) {
            return Err(AuthError::DirectoryNotConfigured);
        }
        Ok(self.users.lock().unwrap().clone())
    }
}

#[derive(Default)]
pub struct RecordingMailer {
    pub sent: Mutex<Vec<Mail>>,
    pub failing: Mutex<HashSet<String>>,
}

#[async_trait]
impl Mailer for RecordingMailer {
    async fn send(&self, mail: &Mail) -> Result<(), MailError> {
        if self.failing.lock().unwrap().contains(&mail.to) {
            return Err(MailError("boîte pleine (simulé)".into()));
        }
        self.sent.lock().unwrap().push(mail.clone());
        Ok(())
    }
}

pub enum Part {
    Text(String),
    File {
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

pub fn text(v: impl Into<String>) -> Part {
    Part::Text(v.into())
}

pub struct TestApp {
    pub state: AppState,
    pub router: Router,
    pub auth: Arc<FakeAuth>,
    pub mailer: Arc<RecordingMailer>,
    pub clock: Arc<ManualClock>,
    pub tmp: tempfile::TempDir,
}

impl TestApp {
    /// Horloge figée au 1er novembre 2026, midi UTC.
    pub async fn new() -> Self {
        Self::with_pool(
            tempfile::tempdir().unwrap(),
            db::connect_in_memory().await.unwrap(),
            |_| {},
        )
    }

    /// The real sign-in: OpenID Connect against `issuer` (a mock provider),
    /// sessions in the database. `tweak` adjusts the configuration.
    pub async fn with_oidc(issuer: &str, tweak: impl FnOnce(&mut Config)) -> Self {
        let issuer = issuer.to_string();
        Self::with_pool(
            tempfile::tempdir().unwrap(),
            db::connect_in_memory().await.unwrap(),
            move |config| {
                config.oidc = Some(OidcConfig {
                    issuer,
                    client_id: OIDC_CLIENT_ID.into(),
                    client_secret: OIDC_CLIENT_SECRET.into(),
                    scopes: ["openid", "profile", "email", "groups"]
                        .map(String::from)
                        .to_vec(),
                    admin_group: "admin".into(),
                });
                tweak(config);
            },
        )
    }

    /// Comme `new`, mais sur une vraie base fichier (WAL, 5 connexions) :
    /// pour les tests de concurrence entre connexions.
    pub async fn with_file_db() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("santa.db");
        let pool = db::connect(path.to_str().unwrap()).await.unwrap();
        Self::with_pool(tmp, pool, |_| {})
    }

    fn with_pool(
        tmp: tempfile::TempDir,
        pool: sqlx::SqlitePool,
        tweak: impl FnOnce(&mut Config),
    ) -> Self {
        let mut config = Config {
            bind_addr: "127.0.0.1:0".into(),
            database_path: ":memory:".into(),
            uploads_dir: tmp.path().join("uploads"),
            auth_url: "http://sso.test".into(),
            auth_public_url: "https://auth.test".into(),
            auth_directory_token: None,
            app_url: ORIGIN.into(),
            oidc: None,
            admin_email: "admin@x.fr".into(),
            smtp: None,
            dev_mode: false,
            dev_user: None,
            mail_delay: Duration::ZERO,
        };
        tweak(&mut config);
        let auth = Arc::new(FakeAuth::default());
        let mailer = Arc::new(RecordingMailer::default());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap(),
        ));
        // Without OIDC settings the sessions are the fake's, as in every API
        // test; with them, the production client is wired exactly as in main.
        let sessions = config.oidc.clone().map(|oidc| {
            let clock: Arc<dyn Clock> = clock.clone();
            Arc::new(OidcSessions::new(
                pool.clone(),
                clock.clone(),
                Arc::new(Oidc::new(oidc, &config.app_url, clock)),
                config.auth_public_url.clone(),
            ))
        });
        let state_auth: Arc<dyn AuthClient> = match &sessions {
            Some(sessions) => Arc::new(OidcAuthClient::new(
                sessions.clone(),
                DirectoryClient::new(config.auth_url.clone(), None),
            )),
            None => auth.clone(),
        };
        let state = AppState {
            pool,
            config: Arc::new(config),
            auth: state_auth,
            sessions,
            mailer: mailer.clone(),
            clock: clock.clone(),
            tasks: TaskTracker::new(),
        };
        let router = routes::router(state.clone());
        Self {
            state,
            router,
            auth,
            mailer,
            clock,
            tmp,
        }
    }

    fn email_of(pseudo: &str) -> String {
        format!("{}@x.fr", pseudo.to_lowercase())
    }

    /// Compte SSO connu de l'annuaire (accès à l'app) mais jamais connecté.
    pub fn add_sso_user(&self, sso_id: i64, pseudo: &str) {
        let mut users = self.auth.users.lock().unwrap();
        if !users.iter().any(|u| u.user_id == sso_id) {
            users.push(SsoUser {
                user_id: sso_id,
                email: Self::email_of(pseudo),
                pseudo: pseudo.into(),
                avatar_path: None,
            });
        }
    }

    /// Ouvre une session et renvoie le jeton du cookie.
    pub fn login(&self, sso_id: i64, pseudo: &str, admin: bool) -> String {
        self.add_sso_user(sso_id, pseudo);
        self.session(sso_id, pseudo, admin)
    }

    fn session(&self, sso_id: i64, pseudo: &str, admin: bool) -> String {
        let token = format!("tok-{sso_id}");
        self.auth.sessions.lock().unwrap().insert(
            token.clone(),
            SsoSession {
                user_id: sso_id,
                email: Self::email_of(pseudo),
                pseudo: pseudo.into(),
                is_admin: admin,
                avatar_path: None,
            },
        );
        token
    }

    pub fn request(
        method: Method,
        path: &str,
        token: Option<&str>,
    ) -> axum::http::request::Builder {
        let mut req = Request::builder().method(method.clone()).uri(path);
        if let Some(t) = token {
            req = req.header(header::COOKIE, format!("theme=dark; {COOKIE}={t}"));
        }
        if method != Method::GET {
            req = req.header(header::ORIGIN, ORIGIN);
        }
        req
    }

    pub async fn call(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Self::request(method, path, token);
        let req = match body {
            Some(v) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        self.send(req).await
    }

    pub async fn get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        self.call(Method::GET, path, Some(token), None).await
    }
    pub async fn post(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, path, Some(token), Some(body)).await
    }
    pub async fn put(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, path, Some(token), Some(body)).await
    }
    pub async fn patch(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, path, Some(token), Some(body))
            .await
    }
    pub async fn delete(
        &self,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.call(Method::DELETE, path, Some(token), body).await
    }

    pub async fn response(&self, req: Request<Body>) -> Response {
        self.router.clone().oneshot(req).await.unwrap()
    }

    pub async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.response(req).await;
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, value)
    }

    pub async fn multipart(
        &self,
        method: Method,
        path: &str,
        token: &str,
        parts: Vec<(&str, Part)>,
    ) -> (StatusCode, Value) {
        let boundary = "XSANTABOUNDARYX";
        let mut body = Vec::new();
        for (name, part) in parts {
            body.extend(format!("--{boundary}\r\n").as_bytes());
            match part {
                Part::Text(v) => {
                    body.extend(
                        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{v}\r\n")
                            .as_bytes(),
                    );
                }
                Part::File {
                    filename,
                    content_type,
                    bytes,
                } => {
                    body.extend(
                        format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n").as_bytes(),
                    );
                    body.extend(bytes);
                    body.extend(b"\r\n");
                }
            }
        }
        body.extend(format!("--{boundary}--\r\n").as_bytes());
        let req = Self::request(method, path, Some(token))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    /// Attend la fin de toutes les tâches de fond (mails).
    pub async fn settle(&self) {
        self.state.tasks.close();
        self.state.tasks.wait().await;
        self.state.tasks.reopen();
    }

    pub async fn player_id(&self, pseudo: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM players WHERE pseudo = ?")
            .bind(pseudo)
            .fetch_one(&self.state.pool)
            .await
            .unwrap()
    }

    pub fn mails_to(&self, email: &str) -> Vec<Mail> {
        self.mailer
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.to == email)
            .cloned()
            .collect()
    }
}
