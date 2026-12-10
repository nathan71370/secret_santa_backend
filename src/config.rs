use std::{path::PathBuf, time::Duration};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub from: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevUser {
    pub email: String,
    pub pseudo: String,
    pub is_admin: bool,
}

/// OpenID Connect relying-party settings. `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct OidcConfig {
    /// Issuer identifier, exactly as the provider publishes it.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub scopes: Vec<String>,
    /// Members of this group (`groups` claim) are administrators.
    pub admin_group: String,
}

impl std::fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("scopes", &self.scopes)
            .field("admin_group", &self.admin_group)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: String,
    pub database_path: String,
    pub uploads_dir: PathBuf,
    /// Internal address of the identity service: directory calls only.
    pub auth_url: String,
    /// Origine publique du SSO, qui sert les photos de profil au navigateur.
    pub auth_public_url: String,
    /// Jeton de service présenté au SSO pour lire l'annuaire (comptes et
    /// adresses). `None` : l'annuaire ne peut pas être relu, le reste marche.
    pub auth_directory_token: Option<String>,
    /// Public origin of the application (`APP_URL`): `Origin` check, mail
    /// links, OpenID Connect redirect URI, cookie attributes.
    pub app_url: String,
    /// `None` only with the development bypass (`AUTH_DEV_USER`).
    pub oidc: Option<OidcConfig>,
    pub admin_email: String,
    /// `None` seulement en développement : les mails sont alors journalisés.
    pub smtp: Option<SmtpConfig>,
    pub dev_mode: bool,
    pub dev_user: Option<DevUser>,
    /// Pause entre deux mails d'une même vague (1 s, comme le Java).
    pub mail_delay: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("la variable {0} est obligatoire")]
    Missing(&'static str),
    #[error("la variable {0} est invalide : {1}")]
    Invalid(&'static str, String),
    #[error("AUTH_DEV_USER court-circuite le SSO : interdit sans APP_ENV=development")]
    DevUserInProduction,
}

impl Config {
    /// Session and sign-in cookies carry the `__Host-` prefix and `Secure`,
    /// except when the application is served over plain http on localhost.
    pub fn secure_cookies(&self) -> bool {
        self.app_url.starts_with("https://")
    }

    pub fn session_cookie(&self) -> &'static str {
        if self.secure_cookies() {
            "__Host-santa_session"
        } else {
            "santa_session"
        }
    }

    /// Short-lived cookie holding the sign-in transaction.
    pub fn login_cookie(&self) -> &'static str {
        if self.secure_cookies() {
            "__Host-santa_login"
        } else {
            "santa_login"
        }
    }

    pub fn redirect_uri(&self) -> String {
        format!("{}/auth/callback", self.app_url)
    }

    /// Sent with every 401. Absolute, so that a front end still running the
    /// previous build (which appends `?next=<absolute URL>`) lands here too.
    pub fn login_url(&self) -> String {
        format!("{}/auth/login", self.app_url)
    }
}

/// `APP_URL` must be a bare origin: https anywhere, http on localhost only.
fn parse_app_url(raw: &str) -> Result<String, ConfigError> {
    let invalid = |why: &str| ConfigError::Invalid("APP_URL", why.to_string());
    let trimmed = raw.trim_end_matches('/');
    let url = url::Url::parse(trimmed).map_err(|e| invalid(&e.to_string()))?;
    let local = matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("[::1]")
    );
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        "http" => return Err(invalid("http n'est accepté que sur localhost")),
        _ => return Err(invalid("origine http(s) attendue")),
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid("origine attendue, sans chemin"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("origine attendue, sans identifiants"));
    }
    Ok(trimmed.to_string())
}

/// Même plancher que `DIRECTORY_TOKEN` côté limperiam-auth.
const MIN_DIRECTORY_TOKEN_LENGTH: usize = 32;

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let var = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let url = |k: &str, default: &str| {
            var(k)
                .unwrap_or_else(|| default.to_string())
                .trim_end_matches('/')
                .to_string()
        };

        let dev_mode = var("APP_ENV").as_deref() == Some("development");

        let dev_user = match var("AUTH_DEV_USER") {
            None => None,
            Some(_) if !dev_mode => return Err(ConfigError::DevUserInProduction),
            Some(raw) => Some(parse_dev_user(&raw)?),
        };

        let admin_email = var("ADMIN_EMAIL")
            .ok_or(ConfigError::Missing("ADMIN_EMAIL"))?
            .to_lowercase();

        let smtp = match var("SMTP_HOST") {
            Some(host) => {
                let port = match var("SMTP_PORT") {
                    None => 587,
                    Some(p) => p
                        .parse()
                        .map_err(|_| ConfigError::Invalid("SMTP_PORT", p.clone()))?,
                };
                let from = var("SMTP_FROM").ok_or(ConfigError::Missing("SMTP_FROM"))?;
                Some(SmtpConfig {
                    host,
                    port,
                    user: var("SMTP_USER"),
                    pass: var("SMTP_PASS"),
                    from,
                })
            }
            None if dev_mode => None,
            None => return Err(ConfigError::Missing("SMTP_HOST")),
        };

        // Le SSO refuse de démarrer avec un jeton plus court : une valeur
        // tronquée au copier-coller est signalée ici plutôt qu'au premier
        // tirage. La valeur elle-même n'est jamais reprise dans l'erreur.
        let auth_directory_token = match var("AUTH_DIRECTORY_TOKEN") {
            Some(t) if t.chars().count() < MIN_DIRECTORY_TOKEN_LENGTH => {
                return Err(ConfigError::Invalid(
                    "AUTH_DIRECTORY_TOKEN",
                    format!(
                        "{} caractères, il en faut au moins {MIN_DIRECTORY_TOKEN_LENGTH}",
                        t.chars().count()
                    ),
                ));
            }
            other => other,
        };

        let app_url = parse_app_url(&var("APP_URL").ok_or(ConfigError::Missing("APP_URL"))?)?;

        // The development bypass needs no provider at all.
        let oidc = match dev_user {
            Some(_) => None,
            None => {
                let issuer = var("OIDC_ISSUER").ok_or(ConfigError::Missing("OIDC_ISSUER"))?;
                if !(issuer.starts_with("https://") || issuer.starts_with("http://")) {
                    return Err(ConfigError::Invalid(
                        "OIDC_ISSUER",
                        "URL http(s) attendue".into(),
                    ));
                }
                Some(OidcConfig {
                    issuer,
                    client_id: var("OIDC_CLIENT_ID")
                        .ok_or(ConfigError::Missing("OIDC_CLIENT_ID"))?,
                    client_secret: var("OIDC_CLIENT_SECRET")
                        .ok_or(ConfigError::Missing("OIDC_CLIENT_SECRET"))?,
                    scopes: var("OIDC_SCOPES")
                        .unwrap_or_else(|| "openid profile email groups".into())
                        .split_whitespace()
                        .map(str::to_string)
                        .collect(),
                    admin_group: var("OIDC_ADMIN_GROUP").unwrap_or_else(|| "admin".into()),
                })
            }
        };

        let mail_delay_ms: u64 = match var("MAIL_DELAY_MS") {
            None => 1000,
            Some(v) => v
                .parse()
                .map_err(|_| ConfigError::Invalid("MAIL_DELAY_MS", v.clone()))?,
        };

        Ok(Config {
            bind_addr: var("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:8080".into()),
            database_path: var("DATABASE_PATH").unwrap_or_else(|| "/data/santa.db".into()),
            uploads_dir: var("UPLOADS_DIR")
                .unwrap_or_else(|| "/data/uploads".into())
                .into(),
            auth_url: url("AUTH_URL", "http://limperiam-auth:3000"),
            auth_public_url: url("AUTH_PUBLIC_URL", "https://auth.limperiam.com"),
            auth_directory_token,
            app_url,
            oidc,
            admin_email,
            smtp,
            dev_mode,
            dev_user,
            mail_delay: Duration::from_millis(mail_delay_ms),
        })
    }
}

fn parse_dev_user(raw: &str) -> Result<DevUser, ConfigError> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    let invalid = || ConfigError::Invalid("AUTH_DEV_USER", "attendu : email,pseudo[,admin]".into());
    let (email, pseudo, is_admin) = match parts.as_slice() {
        [email, pseudo] => (*email, *pseudo, false),
        [email, pseudo, "admin"] => (*email, *pseudo, true),
        _ => return Err(invalid()),
    };
    if !email.contains('@') || pseudo.is_empty() {
        return Err(invalid());
    }
    Ok(DevUser {
        email: email.to_lowercase(),
        pseudo: pseudo.to_string(),
        is_admin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    const PROD: &[(&str, &str)] = &[
        ("ADMIN_EMAIL", "Nathan@X.fr"),
        ("SMTP_HOST", "smtp.x.fr"),
        ("SMTP_FROM", "Santa <santa@x.fr>"),
        ("APP_URL", "https://santa.test"),
        ("OIDC_ISSUER", "https://id.test"),
        ("OIDC_CLIENT_ID", "santa"),
        ("OIDC_CLIENT_SECRET", "s3cret-de-test"),
    ];

    fn without(key: &str) -> Vec<(&'static str, &'static str)> {
        PROD.iter().copied().filter(|(k, _)| *k != key).collect()
    }

    #[test]
    fn valeurs_par_defaut_en_production() {
        let c = Config::from_lookup(lookup(PROD)).unwrap();
        assert_eq!(c.bind_addr, "0.0.0.0:8080");
        assert_eq!(c.database_path, "/data/santa.db");
        assert_eq!(c.uploads_dir, std::path::PathBuf::from("/data/uploads"));
        assert_eq!(c.auth_url, "http://limperiam-auth:3000");
        assert_eq!(c.auth_public_url, "https://auth.limperiam.com");
        assert_eq!(c.app_url, "https://santa.test");
        let oidc = c.oidc.unwrap();
        assert_eq!(oidc.issuer, "https://id.test");
        assert_eq!(oidc.client_id, "santa");
        assert_eq!(oidc.scopes, ["openid", "profile", "email", "groups"]);
        assert_eq!(oidc.admin_group, "admin");
        assert_eq!(c.admin_email, "nathan@x.fr");
        assert_eq!(c.mail_delay, std::time::Duration::from_millis(1000));
        assert!(!c.dev_mode);
        assert_eq!(c.auth_directory_token, None);
        let smtp = c.smtp.unwrap();
        assert_eq!(smtp.port, 587);
        assert_eq!(smtp.user, None);
    }

    #[test]
    fn smtp_host_obligatoire_en_production() {
        let err = Config::from_lookup(lookup(&without("SMTP_HOST"))).unwrap_err();
        assert_eq!(err, ConfigError::Missing("SMTP_HOST"));
    }

    #[test]
    fn admin_email_obligatoire() {
        let err = Config::from_lookup(lookup(&[("SMTP_HOST", "h"), ("SMTP_FROM", "a@x.fr")]))
            .unwrap_err();
        assert_eq!(err, ConfigError::Missing("ADMIN_EMAIL"));
    }

    #[test]
    fn une_variable_vide_compte_comme_absente() {
        let err = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("SMTP_HOST", "  "),
            ("SMTP_FROM", "a@x.fr"),
        ]))
        .unwrap_err();
        assert_eq!(err, ConfigError::Missing("SMTP_HOST"));
    }

    #[test]
    fn developpement_sans_smtp() {
        let c = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("APP_URL", "http://localhost:5173"),
            ("APP_ENV", "development"),
            ("AUTH_DEV_USER", "a@x.fr,A"),
        ]))
        .unwrap();
        assert!(c.dev_mode);
        assert!(c.smtp.is_none());
    }

    #[test]
    fn utilisateur_de_dev_interdit_en_production() {
        let mut env = PROD.to_vec();
        env.push(("AUTH_DEV_USER", "a@x.fr,A,admin"));
        assert_eq!(
            Config::from_lookup(lookup(&env)).unwrap_err(),
            ConfigError::DevUserInProduction
        );
    }

    #[test]
    fn utilisateur_de_dev_lu_en_developpement() {
        let c = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("APP_URL", "http://localhost:5173"),
            ("APP_ENV", "development"),
            ("AUTH_DEV_USER", " Moi@X.fr , Moi , admin "),
        ]))
        .unwrap();
        assert_eq!(
            c.dev_user,
            Some(DevUser {
                email: "moi@x.fr".into(),
                pseudo: "Moi".into(),
                is_admin: true
            })
        );

        let c = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("APP_URL", "http://localhost:5173"),
            ("APP_ENV", "development"),
            ("AUTH_DEV_USER", "pote@x.fr,Pote"),
        ]))
        .unwrap();
        assert!(!c.dev_user.unwrap().is_admin);
    }

    #[test]
    fn jeton_d_annuaire_lu_et_nettoye() {
        let token = "t".repeat(48);
        let padded = format!("  {token}\n");
        let mut env = PROD.to_vec();
        env.push(("AUTH_DIRECTORY_TOKEN", &padded));
        let c = Config::from_lookup(lookup(&env)).unwrap();
        assert_eq!(c.auth_directory_token.as_deref(), Some(token.as_str()));
    }

    #[test]
    fn jeton_d_annuaire_vide_compte_comme_absent() {
        let mut env = PROD.to_vec();
        env.push(("AUTH_DIRECTORY_TOKEN", "   "));
        let c = Config::from_lookup(lookup(&env)).unwrap();
        assert_eq!(c.auth_directory_token, None);
    }

    #[test]
    fn jeton_d_annuaire_trop_court_refuse_sans_le_citer() {
        let short = "s".repeat(31);
        let mut env = PROD.to_vec();
        env.push(("AUTH_DIRECTORY_TOKEN", &short));
        let err = Config::from_lookup(lookup(&env)).unwrap_err();
        assert!(matches!(
            &err,
            ConfigError::Invalid("AUTH_DIRECTORY_TOKEN", detail) if detail.contains("31")
        ));
        assert!(!err.to_string().contains(&short));

        let exact = "s".repeat(32);
        let mut env = PROD.to_vec();
        env.push(("AUTH_DIRECTORY_TOKEN", &exact));
        assert!(Config::from_lookup(lookup(&env)).is_ok());
    }

    #[test]
    fn utilisateur_de_dev_sans_jeton_d_annuaire() {
        let c = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("APP_URL", "http://localhost:5173"),
            ("APP_ENV", "development"),
            ("AUTH_DEV_USER", "a@x.fr,A,admin"),
        ]))
        .unwrap();
        assert!(c.dev_user.is_some());
        assert_eq!(c.auth_directory_token, None);
    }

    #[test]
    fn app_url_et_client_oidc_obligatoires() {
        for key in [
            "APP_URL",
            "OIDC_ISSUER",
            "OIDC_CLIENT_ID",
            "OIDC_CLIENT_SECRET",
        ] {
            let err = Config::from_lookup(lookup(&without(key))).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("la variable {key} est obligatoire")
            );
        }
    }

    #[test]
    fn le_contournement_de_dev_se_passe_du_fournisseur() {
        let c = Config::from_lookup(lookup(&[
            ("ADMIN_EMAIL", "a@x.fr"),
            ("APP_URL", "http://localhost:5173"),
            ("APP_ENV", "development"),
            ("AUTH_DEV_USER", "a@x.fr,A,admin"),
        ]))
        .unwrap();
        assert!(c.oidc.is_none());
    }

    #[test]
    fn app_url_est_une_origine_https_ou_localhost() {
        let with = |v: &'static str| {
            let mut env = without("APP_URL");
            env.push(("APP_URL", v));
            Config::from_lookup(lookup(&env))
        };
        assert!(with("https://santa.test").is_ok());
        assert!(with("http://localhost:5992").is_ok());
        assert!(with("http://127.0.0.1:5992").is_ok());
        for bad in [
            "http://santa.test",
            "https://santa.test/app",
            "santa.test",
            "ftp://santa.test",
            "https://user:pw@santa.test",
        ] {
            assert!(
                matches!(with(bad), Err(ConfigError::Invalid("APP_URL", _))),
                "{bad}"
            );
        }
    }

    #[test]
    fn cookies_host_et_secure_sauf_http_local() {
        let c = Config::from_lookup(lookup(PROD)).unwrap();
        assert!(c.secure_cookies());
        assert_eq!(c.session_cookie(), "__Host-santa_session");
        assert_eq!(c.login_cookie(), "__Host-santa_login");
        assert_eq!(c.redirect_uri(), "https://santa.test/auth/callback");

        let mut env = without("APP_URL");
        env.push(("APP_URL", "http://localhost:5992"));
        let c = Config::from_lookup(lookup(&env)).unwrap();
        assert!(!c.secure_cookies());
        assert_eq!(c.session_cookie(), "santa_session");
        assert_eq!(c.login_cookie(), "santa_login");
    }

    #[test]
    fn portee_et_groupe_admin_reglables_secret_jamais_affiche() {
        let mut env = PROD.to_vec();
        env.push(("OIDC_SCOPES", " openid  email "));
        env.push(("OIDC_ADMIN_GROUP", "chefs"));
        let c = Config::from_lookup(lookup(&env)).unwrap();
        let oidc = c.oidc.clone().unwrap();
        assert_eq!(oidc.scopes, ["openid", "email"]);
        assert_eq!(oidc.admin_group, "chefs");
        assert!(!format!("{c:?}").contains("s3cret-de-test"));
    }

    #[test]
    fn port_smtp_invalide() {
        let mut env = PROD.to_vec();
        env.push(("SMTP_PORT", "abc"));
        assert!(matches!(
            Config::from_lookup(lookup(&env)).unwrap_err(),
            ConfigError::Invalid("SMTP_PORT", _)
        ));
    }

    #[test]
    fn slash_final_retire_des_urls() {
        let mut env = PROD.to_vec();
        env.retain(|(k, _)| *k != "APP_URL");
        env.push(("APP_URL", "http://localhost:5173/"));
        env.push(("AUTH_URL", "http://sso:3000/"));
        env.push(("AUTH_PUBLIC_URL", "http://localhost:3000/"));
        let c = Config::from_lookup(lookup(&env)).unwrap();
        assert_eq!(c.app_url, "http://localhost:5173");
        assert_eq!(c.auth_url, "http://sso:3000");
        assert_eq!(c.auth_public_url, "http://localhost:3000");
    }
}
