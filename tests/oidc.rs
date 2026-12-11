//! Sign-in by OpenID Connect, end to end against a mock provider: the routes
//! under `/auth`, the server-side sessions and their renewal. ID tokens are
//! signed with a throwaway ES256 key that the mock JWKS endpoint publishes.

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::Duration;
use common::{COOKIE, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, ORIGIN, TestApp};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use secret_santa::{clock::Clock, config::Config, routes::auth::sanitize_next};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tower::ServiceExt;
use wiremock::{
    Mock, MockGuard, MockServer, ResponseTemplate,
    matchers::{body_string_contains, header as header_is, method, path},
};

const LOGIN_COOKIE: &str = "__Host-santa_login";

// ---------------------------------------------------------------- provider

struct Key {
    signing: SigningKey,
    kid: &'static str,
}

impl Key {
    /// Deterministic throwaway key: nothing here protects anything.
    fn new(seed: u8, kid: &'static str) -> Self {
        Self {
            signing: SigningKey::from_slice(&[seed; 32]).unwrap(),
            kid,
        }
    }

    fn jwk(&self) -> Value {
        let point = self.signing.verifying_key().to_sec1_point(false);
        json!({
            "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": self.kid,
            "x": B64.encode(point.x().unwrap()),
            "y": B64.encode(point.y().unwrap()),
        })
    }

    fn sign(&self, claims: &Value) -> String {
        let header = json!({ "alg": "ES256", "typ": "JWT", "kid": self.kid });
        let input = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims.to_string())
        );
        let signature: Signature = self.signing.sign(input.as_bytes());
        format!("{input}.{}", B64.encode(signature.to_bytes()))
    }
}

struct Provider {
    server: MockServer,
    key: Key,
}

impl Provider {
    async fn start() -> Self {
        Self::start_with(true).await
    }

    async fn start_with(end_session: bool) -> Self {
        let provider = Self::silent().await;
        provider.publish(end_session).await;
        provider
    }

    /// Listening, but with no discovery document yet.
    async fn silent() -> Self {
        Self {
            server: MockServer::start().await,
            key: Key::new(7, "k1"),
        }
    }

    fn issuer(&self) -> String {
        self.server.uri()
    }

    async fn publish(&self, end_session: bool) {
        let iss = self.issuer();
        let mut doc = json!({
            "issuer": iss,
            "authorization_endpoint": format!("{iss}/authorize"),
            "token_endpoint": format!("{iss}/token"),
            "jwks_uri": format!("{iss}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["ES256"],
            "token_endpoint_auth_methods_supported": ["client_secret_basic"],
            "code_challenge_methods_supported": ["S256"],
        });
        if end_session {
            doc["end_session_endpoint"] = json!(format!("{iss}/logout"));
        }
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc))
            .mount(&self.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "keys": [self.key.jwk()] })),
            )
            .mount(&self.server)
            .await;
    }

    /// Claims of a valid ID token for account 7, Alice.
    fn claims(&self, app: &TestApp, nonce: &str) -> Value {
        let now = app.clock.now().timestamp();
        json!({
            "iss": self.issuer(),
            "aud": OIDC_CLIENT_ID,
            "sub": "7",
            "iat": now,
            "exp": now + 300,
            "nonce": nonce,
            "name": "Alice",
            "preferred_username": "alice",
            "email": "Alice@X.fr",
            "email_verified": true,
            "groups": ["potes"],
        })
    }

    fn token_response(&self, n: u32, id_token: Option<String>) -> Value {
        let mut body = json!({
            "access_token": format!("at-{n}"),
            "token_type": "Bearer",
            "expires_in": 300,
            "refresh_token": format!("rt-{n}"),
        });
        if let Some(t) = id_token {
            body["id_token"] = json!(t);
        }
        body
    }

    /// Token endpoint for the code exchange, for as long as the guard lives.
    async fn on_code(&self, response: ResponseTemplate) -> MockGuard {
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .respond_with(response)
            .mount_as_scoped(&self.server)
            .await
    }

    /// Token endpoint for a refresh with `refresh_token`.
    async fn on_refresh(&self, refresh_token: &str, response: ResponseTemplate) -> MockGuard {
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains(format!(
                "refresh_token={refresh_token}"
            )))
            .respond_with(response)
            .mount_as_scoped(&self.server)
            .await
    }

    async fn token_requests(&self, grant: &str) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/token")
            .map(|r| String::from_utf8(r.body).unwrap())
            .filter(|b| b.contains(&format!("grant_type={grant}")))
            .collect()
    }
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

// ---------------------------------------------------------------- browser

fn set_cookies(res: &Response) -> Vec<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

/// The `Set-Cookie` line for `name`, if any.
fn set_cookie(res: &Response, name: &str) -> Option<String> {
    set_cookies(res)
        .into_iter()
        .find(|c| c.starts_with(&format!("{name}=")))
}

fn cookie_value(line: &str) -> String {
    line.split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string()
}

fn attributes(line: &str) -> Vec<String> {
    line.split(';')
        .skip(1)
        .map(|a| a.trim().to_string())
        .collect()
}

fn location(res: &Response) -> String {
    res.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string()
}

fn query_of(url: &str) -> HashMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn get(path: &str, cookies: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::get(path);
    if !cookies.is_empty() {
        let line = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        req = req.header(header::COOKIE, line);
    }
    req.body(Body::empty()).unwrap()
}

/// A sign-in under way: what the browser holds after `/auth/login`.
struct Started {
    state: String,
    nonce: String,
    challenge: String,
    /// Value of the transaction cookie.
    transaction: String,
}

async fn start_login(app: &TestApp, next: Option<&str>) -> Started {
    let path = match next {
        Some(n) => format!(
            "/auth/login?next={}",
            url::form_urlencoded::byte_serialize(n.as_bytes()).collect::<String>()
        ),
        None => "/auth/login".to_string(),
    };
    let res = app.response(get(&path, &[])).await;
    assert_eq!(res.status(), StatusCode::FOUND, "login must redirect");
    let q = query_of(&location(&res));
    Started {
        state: q["state"].clone(),
        nonce: q["nonce"].clone(),
        challenge: q["code_challenge"].clone(),
        transaction: cookie_value(&set_cookie(&res, LOGIN_COOKIE).expect("transaction cookie")),
    }
}

async fn callback(app: &TestApp, started: &Started, query: &str) -> Response {
    app.response(get(
        &format!("/auth/callback?{query}"),
        &[(LOGIN_COOKIE, &started.transaction)],
    ))
    .await
}

/// Full sign-in with the ID token claims adjusted by `tweak`. Returns the
/// callback response.
async fn sign_in_with(
    app: &TestApp,
    provider: &Provider,
    next: Option<&str>,
    key: &Key,
    tweak: impl FnOnce(&mut Value),
) -> Response {
    let started = start_login(app, next).await;
    let mut claims = provider.claims(app, &started.nonce);
    tweak(&mut claims);
    let _token = provider
        .on_code(ok(provider.token_response(1, Some(key.sign(&claims)))))
        .await;
    callback(app, &started, &format!("code=abc&state={}", started.state)).await
}

/// Signs Alice in and returns her session cookie value.
async fn sign_in(app: &TestApp, provider: &Provider) -> String {
    let res = sign_in_with(app, provider, None, &provider.key, |_| {}).await;
    assert_eq!(res.status(), StatusCode::FOUND);
    cookie_value(&set_cookie(&res, COOKIE).expect("session cookie"))
}

async fn me(app: &TestApp, session: &str) -> (StatusCode, Value) {
    app.send(get("/api/me", &[(COOKIE, session)])).await
}

async fn session_count(app: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(&app.state.pool)
        .await
        .unwrap()
}

async fn stored(app: &TestApp, column: &str) -> Option<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {column} FROM sessions"
    )))
    .fetch_one(&app.state.pool)
    .await
    .unwrap()
}

/// The sign-in was refused: an error page, no session, no session cookie.
async fn assert_refused(app: &TestApp, res: Response, expected: StatusCode) -> String {
    assert_eq!(res.status(), expected);
    assert!(set_cookie(&res, COOKIE).is_none(), "no session cookie");
    assert!(res.headers().get(header::LOCATION).is_none());
    let content_type = res.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_string();
    assert!(content_type.starts_with("text/html"), "{content_type}");
    assert_eq!(session_count(app).await, 0);
    let bytes = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn oidc_app(provider: &Provider) -> TestApp {
    TestApp::with_oidc(&provider.issuer(), |_| {}).await
}

// ------------------------------------------------------------------ login

#[tokio::test]
async fn login_redirects_to_the_provider_with_pkce_state_and_nonce() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;

    let res = app.response(get("/auth/login?next=/joueurs", &[])).await;
    assert_eq!(res.status(), StatusCode::FOUND);
    let to = location(&res);
    assert!(
        to.starts_with(&format!("{}/authorize?", provider.issuer())),
        "{to}"
    );
    let q = query_of(&to);
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], OIDC_CLIENT_ID);
    assert_eq!(q["redirect_uri"], format!("{ORIGIN}/auth/callback"));
    assert_eq!(q["scope"], "openid profile email groups");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["code_challenge"].len(), 43);
    assert!(q["state"].len() >= 22);
    assert!(q["nonce"].len() >= 22);
    assert_ne!(q["state"], q["nonce"]);

    let cookie = set_cookie(&res, LOGIN_COOKIE).expect("transaction cookie");
    let attrs = attributes(&cookie);
    for expected in [
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/",
        "Max-Age=600",
    ] {
        assert!(
            attrs.iter().any(|a| a == expected),
            "{expected} in {cookie}"
        );
    }
    assert!(!attrs.iter().any(|a| a.starts_with("Domain")));
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(session_count(&app).await, 0);

    // Each attempt has its own state, nonce and verifier.
    let again = start_login(&app, None).await;
    assert_ne!(again.state, q["state"]);
    assert_ne!(again.nonce, q["nonce"]);
    assert_ne!(again.challenge, q["code_challenge"]);
}

#[tokio::test]
async fn discovery_is_retried_lazily_when_the_provider_was_down() {
    let provider = Provider::silent().await;
    // Built while the provider publishes nothing: no panic, no crash.
    let app = oidc_app(&provider).await;
    let res = app.response(get("/auth/login", &[])).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(set_cookie(&res, LOGIN_COOKIE).is_none());

    provider.publish(true).await;
    let res = app.response(get("/auth/login", &[])).await;
    assert_eq!(res.status(), StatusCode::FOUND);
}

// --------------------------------------------------------------- callback

#[tokio::test]
async fn callback_with_a_valid_token_opens_a_session_and_returns_to_next() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;

    let started = start_login(&app, Some("/joueurs/3?onglet=cadeaux")).await;
    let id_token = provider.key.sign(&provider.claims(&app, &started.nonce));
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{OIDC_CLIENT_ID}:{OIDC_CLIENT_SECRET}"))
    );
    // client_secret_basic, the code, the redirect URI: anything else is a 404.
    let _token = Mock::given(method("POST"))
        .and(path("/token"))
        .and(header_is("authorization", basic.as_str()))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code=abc"))
        .and(body_string_contains(
            "redirect_uri=https%3A%2F%2Fsanta.test%2Fauth%2Fcallback",
        ))
        .respond_with(ok(provider.token_response(1, Some(id_token.clone()))))
        .mount_as_scoped(&provider.server)
        .await;

    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_eq!(res.status(), StatusCode::FOUND);
    assert_eq!(location(&res), "/joueurs/3?onglet=cadeaux");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");

    // PKCE: the verifier sent to the token endpoint matches the challenge.
    let exchange = provider.token_requests("authorization_code").await;
    assert_eq!(exchange.len(), 1);
    let form: HashMap<String, String> = url::form_urlencoded::parse(exchange[0].as_bytes())
        .into_owned()
        .collect();
    assert_eq!(
        B64.encode(Sha256::digest(form["code_verifier"].as_bytes())),
        started.challenge
    );
    assert!(
        !form.contains_key("client_secret"),
        "secret only in the header"
    );

    // The transaction cookie is cleared, the session cookie set.
    let cleared = set_cookie(&res, LOGIN_COOKIE).expect("transaction cookie cleared");
    assert!(attributes(&cleared).iter().any(|a| a == "Max-Age=0"));
    let cookie = set_cookie(&res, COOKIE).expect("session cookie");
    let session = cookie_value(&cookie);

    // Only the SHA-256 of the identifier is stored.
    assert_eq!(session_count(&app).await, 1);
    assert_eq!(
        stored(&app, "id_hash").await.unwrap(),
        hex::encode(Sha256::digest(session.as_bytes()))
    );
    assert_eq!(stored(&app, "sub").await.as_deref(), Some("7"));
    assert_eq!(stored(&app, "email").await.as_deref(), Some("Alice@X.fr"));
    assert_eq!(stored(&app, "name").await.as_deref(), Some("Alice"));
    assert_eq!(stored(&app, "access_token").await.as_deref(), Some("at-1"));
    assert_eq!(stored(&app, "refresh_token").await.as_deref(), Some("rt-1"));
    assert_eq!(stored(&app, "id_token").await, Some(id_token));
    let (expires, access_expires, created): (String, String, String) =
        sqlx::query_as("SELECT expires_at, access_expires_at, created_at FROM sessions")
            .fetch_one(&app.state.pool)
            .await
            .unwrap();
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc();
    assert_eq!(at(&created), app.clock.now());
    assert_eq!(at(&expires), app.clock.now() + Duration::days(30));
    assert_eq!(
        at(&access_expires),
        app.clock.now() + Duration::seconds(300)
    );

    // The API recognises the session; the account number is the `sub`.
    let (status, body) = me(&app, &session).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pseudo"], "Alice");
    assert_eq!(body["email"], "alice@x.fr");
    assert_eq!(body["isAdmin"], false);
    let sso_id: i64 = sqlx::query_scalar("SELECT sso_user_id FROM players WHERE id = ?")
        .bind(body["playerId"].as_i64().unwrap())
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(sso_id, 7);
}

#[tokio::test]
async fn session_cookie_attributes() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |_| {}).await;
    let cookie = set_cookie(&res, COOKIE).expect("__Host- session cookie");
    let mut attrs = attributes(&cookie);
    attrs.sort();
    assert_eq!(
        attrs,
        [
            "HttpOnly",
            "Max-Age=2592000",
            "Path=/",
            "SameSite=Lax",
            "Secure"
        ]
    );
    // 256 random bits.
    let value = cookie_value(&cookie);
    assert_eq!(hex::decode(&value).unwrap().len(), 32);
    let other = sign_in(&app, &provider).await;
    assert_ne!(other, value);
}

#[tokio::test]
async fn plain_http_on_localhost_drops_the_host_prefix_and_secure() {
    let provider = Provider::start().await;
    let app = TestApp::with_oidc(&provider.issuer(), |c: &mut Config| {
        c.app_url = "http://localhost:5992".into();
    })
    .await;

    let res = app.response(get("/auth/login", &[])).await;
    let q = query_of(&location(&res));
    assert_eq!(q["redirect_uri"], "http://localhost:5992/auth/callback");
    let login = set_cookie(&res, "santa_login").expect("unprefixed transaction cookie");
    assert!(!attributes(&login).iter().any(|a| a == "Secure"));

    let claims = provider.claims(&app, &q["nonce"]);
    let _token = provider
        .on_code(ok(
            provider.token_response(1, Some(provider.key.sign(&claims)))
        ))
        .await;
    let res = app
        .response(get(
            &format!("/auth/callback?code=abc&state={}", q["state"]),
            &[("santa_login", &cookie_value(&login))],
        ))
        .await;
    assert_eq!(res.status(), StatusCode::FOUND);
    let cookie = set_cookie(&res, "santa_session").expect("unprefixed session cookie");
    let mut attrs = attributes(&cookie);
    attrs.sort();
    assert_eq!(
        attrs,
        ["HttpOnly", "Max-Age=2592000", "Path=/", "SameSite=Lax"]
    );

    let (status, _) = app
        .send(get("/api/me", &[("santa_session", &cookie_value(&cookie))]))
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn admin_is_decided_by_the_groups_claim() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["groups"] = json!(["potes", "admin"]);
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.1["isAdmin"], true);

    // No `groups` claim at all: not an administrator.
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c.as_object_mut().unwrap().remove("groups");
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.1["isAdmin"], false);

    // OIDC_ADMIN_GROUP names the group.
    let app = TestApp::with_oidc(&provider.issuer(), |c: &mut Config| {
        c.oidc.as_mut().unwrap().admin_group = "chefs".into();
    })
    .await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["groups"] = json!(["admin"]);
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.1["isAdmin"], false);
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["groups"] = json!(["chefs"]);
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.1["isAdmin"], true);
}

#[tokio::test]
async fn name_falls_back_to_preferred_username() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c.as_object_mut().unwrap().remove("name");
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.1["pseudo"], "alice");

    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c.as_object_mut().unwrap().remove("name");
        c.as_object_mut().unwrap().remove("preferred_username");
    })
    .await;
    assert_refused(&app, res, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn picture_on_the_provider_origin_becomes_the_avatar() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["picture"] = json!("https://auth.test/avatars/7.jpg?v=3");
    })
    .await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    let (_, body) = me(&app, &session).await;
    assert_eq!(body["avatarUrl"], "https://auth.test/avatars/7.jpg?v=3");
    // Stored like the directory stores it: relative to that origin.
    let path: Option<String> = sqlx::query_scalar("SELECT avatar_path FROM players")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(path.as_deref(), Some("/avatars/7.jpg?v=3"));

    // A picture hosted anywhere else is not loaded: initials.
    for foreign in [
        "https://evil.test/x.jpg",
        "https://auth.test.evil.test/avatars/7.jpg",
        "https://auth.test//evil.test/x.jpg",
        "/avatars/7.jpg",
    ] {
        let app = oidc_app(&provider).await;
        let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
            c["picture"] = json!(foreign);
        })
        .await;
        let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
        assert_eq!(
            me(&app, &session).await.1["avatarUrl"],
            Value::Null,
            "{foreign}"
        );
    }
}

#[tokio::test]
async fn callback_refuses_a_wrong_nonce() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["nonce"] = json!("un-autre-nonce");
    })
    .await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;

    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c.as_object_mut().unwrap().remove("nonce");
    })
    .await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn callback_refuses_a_wrong_audience() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["aud"] = json!("tierlistrr");
    })
    .await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn callback_refuses_a_wrong_issuer() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["iss"] = json!("https://evil.test");
    })
    .await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn callback_refuses_a_bad_signature() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    // Same key id, another key: the signature does not verify.
    let forged = Key::new(9, "k1");
    let res = sign_in_with(&app, &provider, None, &forged, |_| {}).await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;

    // A valid token whose payload was altered afterwards.
    let started = start_login(&app, None).await;
    let token = provider.key.sign(&provider.claims(&app, &started.nonce));
    let mut parts: Vec<String> = token.split('.').map(String::from).collect();
    let mut claims = provider.claims(&app, &started.nonce);
    claims["groups"] = json!(["admin"]);
    parts[1] = B64.encode(claims.to_string());
    let _token = provider
        .on_code(ok(provider.token_response(1, Some(parts.join(".")))))
        .await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;

    // An unsigned token.
    let started = start_login(&app, None).await;
    let claims = provider.claims(&app, &started.nonce);
    let unsigned = format!(
        "{}.{}.",
        B64.encode(json!({ "alg": "none" }).to_string()),
        B64.encode(claims.to_string())
    );
    let _token = provider
        .on_code(ok(provider.token_response(1, Some(unsigned))))
        .await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn callback_refuses_an_expired_token_and_a_missing_one() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let now = app.clock.now().timestamp();
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["iat"] = json!(now - 900);
        c["exp"] = json!(now - 600);
    })
    .await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;

    let started = start_login(&app, None).await;
    let _token = provider.on_code(ok(provider.token_response(1, None))).await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn callback_refuses_a_non_numeric_sub() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    for sub in [
        "alice",
        "7a",
        "007",
        "0",
        "-7",
        "+7",
        " 7",
        "7.0",
        "1234567890123456",
        "c0ffee00-0000-4000-8000-000000000007",
    ] {
        let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
            c["sub"] = json!(sub);
        })
        .await;
        let page = assert_refused(&app, res, StatusCode::FORBIDDEN).await;
        assert!(
            page.contains("identifiant de compte"),
            "clear page for {sub}"
        );
    }
    // The largest accepted number: 15 digits.
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["sub"] = json!("999999999999999");
    })
    .await;
    assert_eq!(res.status(), StatusCode::FOUND);
}

#[tokio::test]
async fn callback_refuses_a_missing_email() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c.as_object_mut().unwrap().remove("email");
    })
    .await;
    let page = assert_refused(&app, res, StatusCode::FORBIDDEN).await;
    assert!(page.contains("adresse"));

    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["email"] = json!("  ");
    })
    .await;
    assert_refused(&app, res, StatusCode::FORBIDDEN).await;

    // An address the provider says it has not verified could claim the
    // record of someone else: refused as well.
    let res = sign_in_with(&app, &provider, None, &provider.key, |c| {
        c["email_verified"] = json!(false);
    })
    .await;
    assert_refused(&app, res, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn callback_refuses_a_state_that_is_not_the_transaction_s() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let _token = provider.on_code(ok(provider.token_response(1, None))).await;

    let started = start_login(&app, None).await;
    let res = callback(&app, &started, "code=abc&state=un-autre-etat").await;
    assert_refused(&app, res, StatusCode::BAD_REQUEST).await;

    // No transaction cookie (another browser), or a garbled one.
    let res = app
        .response(get(
            &format!("/auth/callback?code=abc&state={}", started.state),
            &[],
        ))
        .await;
    assert_refused(&app, res, StatusCode::BAD_REQUEST).await;
    let res = app
        .response(get(
            &format!("/auth/callback?code=abc&state={}", started.state),
            &[(LOGIN_COOKIE, "n-importe-quoi")],
        ))
        .await;
    assert_refused(&app, res, StatusCode::BAD_REQUEST).await;

    // No code.
    let res = callback(&app, &started, &format!("state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::BAD_REQUEST).await;

    // An `iss` parameter (RFC 9207) naming another issuer.
    let res = callback(
        &app,
        &started,
        &format!(
            "code=abc&state={}&iss=https%3A%2F%2Fevil.test",
            started.state
        ),
    )
    .await;
    assert_refused(&app, res, StatusCode::BAD_REQUEST).await;

    // None of these reached the token endpoint.
    assert!(
        provider
            .token_requests("authorization_code")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn callback_shows_a_page_when_the_provider_refuses() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;

    // The person is not allowed in this application.
    let started = start_login(&app, None).await;
    let res = callback(
        &app,
        &started,
        &format!(
            "error=access_denied&error_description=%3Cscript%3Ealert(1)%3C%2Fscript%3E&state={}",
            started.state
        ),
    )
    .await;
    let page = assert_refused(&app, res, StatusCode::FORBIDDEN).await;
    assert!(
        !page.contains("<script>"),
        "nothing from the query is echoed"
    );

    // The code is refused at the token endpoint.
    let started = start_login(&app, None).await;
    let _token = provider
        .on_code(ResponseTemplate::new(400).set_body_json(json!({ "error": "invalid_grant" })))
        .await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::BAD_GATEWAY).await;
    drop(_token);

    // The token endpoint is down.
    let started = start_login(&app, None).await;
    let _token = provider.on_code(ResponseTemplate::new(500)).await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    assert_refused(&app, res, StatusCode::SERVICE_UNAVAILABLE).await;
}

// ------------------------------------------------------------- next paths

#[test]
fn next_keeps_local_paths_only() {
    for ok in [
        "/",
        "/joueurs",
        "/joueurs/3?onglet=cadeaux#haut",
        "/a%2F%2Fb",
    ] {
        assert_eq!(sanitize_next(Some(ok)), ok, "{ok}");
    }
    for bad in [
        "",
        "joueurs",
        "//evil.test",
        "//evil.test/x",
        "/\\evil.test",
        "/joueurs\\x",
        "\\\\evil.test",
        "https://evil.test/",
        "http:/evil.test",
        "javascript:alert(1)",
        "/joueurs\nSet-Cookie: x=1",
        "/joueurs\r\n",
        "/\tjoueurs",
        "/joueurs\u{0}",
        "/joueurs\u{7f}",
        " /joueurs",
        "/x//y",
        "/admin?x=https://exemple.test/",
        "/x/../auth/login",
        "/auth",
        "/auth/login",
        "/auth/logout",
    ] {
        assert_eq!(sanitize_next(Some(bad)), "/", "{bad:?}");
    }
    assert_eq!(sanitize_next(None), "/");
    assert_eq!(sanitize_next(Some(&format!("/{}", "a".repeat(2000)))), "/");
    // Non-ASCII and spaces are percent-encoded, not dropped.
    assert_eq!(
        sanitize_next(Some("/joueurs?q=é à")),
        "/joueurs?q=%C3%A9%20%C3%A0"
    );
    // Dot segments are resolved, never out of the origin.
    assert_eq!(sanitize_next(Some("/a/../../b")), "/b");
    assert_eq!(sanitize_next(Some("/authentique")), "/authentique");
}

#[tokio::test]
async fn a_foreign_next_ends_on_the_home_page() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    for next in ["//evil.test", "https://evil.test/", "/\\evil.test"] {
        let res = sign_in_with(&app, &provider, Some(next), &provider.key, |_| {}).await;
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(location(&res), "/", "{next}");
    }
}

// ---------------------------------------------------------------- renewal

fn refreshed_claims(provider: &Provider, app: &TestApp) -> Value {
    let mut claims = provider.claims(app, "");
    // A renewed ID token carries no nonce.
    claims.as_object_mut().unwrap().remove("nonce");
    claims
}

#[tokio::test]
async fn a_fresh_access_token_needs_no_provider() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(299));
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
    assert!(provider.token_requests("refresh_token").await.is_empty());
}

#[tokio::test]
async fn an_expired_access_token_is_renewed_and_the_claims_re_read() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    assert_eq!(me(&app, &session).await.1["isAdmin"], false);

    app.clock.advance(Duration::seconds(301));
    let mut claims = refreshed_claims(&provider, &app);
    claims["name"] = json!("Alicia");
    claims["groups"] = json!(["admin"]);
    let renewed = provider.key.sign(&claims);
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{OIDC_CLIENT_ID}:{OIDC_CLIENT_SECRET}"))
    );
    let _refresh = Mock::given(method("POST"))
        .and(path("/token"))
        .and(header_is("authorization", basic.as_str()))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=rt-1"))
        .respond_with(ok(provider.token_response(2, Some(renewed.clone()))))
        .mount_as_scoped(&provider.server)
        .await;

    let (status, body) = me(&app, &session).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pseudo"], "Alicia");
    assert_eq!(body["isAdmin"], true);

    // Rotation: the new refresh token replaces the old one.
    assert_eq!(stored(&app, "refresh_token").await.as_deref(), Some("rt-2"));
    assert_eq!(stored(&app, "access_token").await.as_deref(), Some("at-2"));
    assert_eq!(stored(&app, "id_token").await, Some(renewed));
    assert_eq!(stored(&app, "name").await.as_deref(), Some("Alicia"));

    // Renewed for five minutes: no second call.
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
    assert_eq!(provider.token_requests("refresh_token").await.len(), 1);

    // The next renewal presents the rotated token.
    drop(_refresh);
    app.clock.advance(Duration::seconds(301));
    let _refresh = provider
        .on_refresh("rt-2", ok(provider.token_response(3, None)))
        .await;
    let (status, body) = me(&app, &session).await;
    assert_eq!(status, StatusCode::OK);
    // No ID token in that answer: the claims stay as they were.
    assert_eq!(body["pseudo"], "Alicia");
    assert_eq!(body["isAdmin"], true);
    assert_eq!(stored(&app, "refresh_token").await.as_deref(), Some("rt-3"));

    // Renewal never extends the 30 days.
    let expires: String = stored(&app, "expires_at").await.unwrap();
    let created: String = stored(&app, "created_at").await.unwrap();
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc();
    assert_eq!(at(&expires), at(&created) + Duration::days(30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_of_one_session_share_a_single_refresh() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));

    // The provider rotates: `rt-1` works once. A second presentation would
    // find no mock (404) and fail the request.
    let claims = refreshed_claims(&provider, &app);
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=rt-1"))
        .respond_with(
            ok(provider.token_response(2, Some(provider.key.sign(&claims))))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&provider.server)
        .await;

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let router = app.router.clone();
        let req = get("/api/me", &[(COOKIE, &session)]);
        tasks.push(tokio::spawn(async move {
            router.oneshot(req).await.unwrap().status()
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(provider.token_requests("refresh_token").await.len(), 1);
    assert_eq!(stored(&app, "refresh_token").await.as_deref(), Some("rt-2"));
}

#[tokio::test]
async fn two_sessions_renew_independently() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let first = sign_in(&app, &provider).await;
    let second = sign_in(&app, &provider).await;
    assert_eq!(session_count(&app).await, 2);
    app.clock.advance(Duration::seconds(301));
    // Both sessions hold `rt-1` here (the mock hands out the same token).
    let _refresh = provider
        .on_refresh("rt-1", ok(provider.token_response(2, None)))
        .await;
    assert_eq!(me(&app, &first).await.0, StatusCode::OK);
    assert_eq!(me(&app, &second).await.0, StatusCode::OK);
    assert_eq!(provider.token_requests("refresh_token").await.len(), 2);
}

#[tokio::test]
async fn invalid_grant_ends_the_session() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));
    let _refresh = provider
        .on_refresh(
            "rt-1",
            ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "session ended"
            })),
        )
        .await;

    let (status, body) = me(&app, &session).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "NOT_AUTHENTICATED");
    assert_eq!(body["loginUrl"], format!("{ORIGIN}/auth/login"));
    assert_eq!(session_count(&app).await, 0);

    // Signed out for good: no further call to the provider.
    assert_eq!(me(&app, &session).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(provider.token_requests("refresh_token").await.len(), 1);
}

#[tokio::test]
async fn provider_down_answers_503_and_keeps_the_session() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));

    for outage in [
        ResponseTemplate::new(500),
        ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>"),
        // Not the provider's verdict on this session: a broken client setup
        // must not sign everybody out.
        ResponseTemplate::new(401).set_body_json(json!({ "error": "invalid_client" })),
    ] {
        let _refresh = provider.on_refresh("rt-1", outage).await;
        let (status, body) = me(&app, &session).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "IDENTITY_UNAVAILABLE");
        assert_eq!(session_count(&app).await, 1);
        assert_eq!(stored(&app, "refresh_token").await.as_deref(), Some("rt-1"));
    }

    // Back up: the same session carries on.
    let _refresh = provider
        .on_refresh("rt-1", ok(provider.token_response(2, None)))
        .await;
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
}

#[tokio::test]
async fn provider_unreachable_answers_503_and_keeps_the_session() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));
    // Connection refused from now on.
    drop(provider);
    let (status, _) = me(&app, &session).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(session_count(&app).await, 1);
}

#[tokio::test]
async fn a_renewed_token_for_someone_else_ends_the_session() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));
    let mut claims = refreshed_claims(&provider, &app);
    claims["sub"] = json!("8");
    let _refresh = provider
        .on_refresh(
            "rt-1",
            ok(provider.token_response(2, Some(provider.key.sign(&claims)))),
        )
        .await;
    assert_eq!(me(&app, &session).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(session_count(&app).await, 0);
}

#[tokio::test]
async fn a_renewed_token_with_a_bad_signature_ends_the_session() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    app.clock.advance(Duration::seconds(301));
    let mut claims = refreshed_claims(&provider, &app);
    claims["groups"] = json!(["admin"]);
    let forged = Key::new(9, "k1").sign(&claims);
    let _refresh = provider
        .on_refresh("rt-1", ok(provider.token_response(2, Some(forged))))
        .await;
    assert_eq!(me(&app, &session).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(session_count(&app).await, 0);
}

#[tokio::test]
async fn a_session_without_refresh_token_ends_with_its_access_token() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let started = start_login(&app, None).await;
    let claims = provider.claims(&app, &started.nonce);
    let mut body = provider.token_response(1, Some(provider.key.sign(&claims)));
    body.as_object_mut().unwrap().remove("refresh_token");
    let _token = provider.on_code(ok(body)).await;
    let res = callback(&app, &started, &format!("code=abc&state={}", started.state)).await;
    let session = cookie_value(&set_cookie(&res, COOKIE).unwrap());
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
    app.clock.advance(Duration::seconds(301));
    assert_eq!(me(&app, &session).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(session_count(&app).await, 0);
}

#[tokio::test]
async fn a_session_ends_thirty_days_after_sign_in_and_expired_rows_are_swept() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let old = sign_in(&app, &provider).await;
    app.clock.advance(Duration::days(29));
    let recent = sign_in(&app, &provider).await;
    assert_eq!(session_count(&app).await, 2);

    app.clock.advance(Duration::days(1) + Duration::seconds(1));
    // Even a working refresh token does not carry a session past 30 days.
    let _refresh = provider
        .on_refresh("rt-1", ok(provider.token_response(2, None)))
        .await;
    assert_eq!(me(&app, &old).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(me(&app, &recent).await.0, StatusCode::OK);
    assert_eq!(session_count(&app).await, 1);

    // The sweep removes what nobody came back for.
    app.clock.advance(Duration::days(40));
    let sessions = app.state.sessions.clone().unwrap();
    assert_eq!(sessions.sweep().await.unwrap(), 1);
    assert_eq!(session_count(&app).await, 0);
}

#[tokio::test]
async fn an_unknown_or_malformed_session_cookie_is_signed_out() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    sign_in(&app, &provider).await;
    for value in ["", "inconnu", &"0".repeat(64), "' OR 1=1 --"] {
        let (status, _) = me(&app, value).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{value:?}");
    }
    // The stored hash is not a session identifier.
    let hash = stored(&app, "id_hash").await.unwrap();
    assert_eq!(me(&app, &hash).await.0, StatusCode::UNAUTHORIZED);
}

// ----------------------------------------------------------------- logout

fn logout(origin: Option<&str>, session: Option<&str>) -> Request<Body> {
    let mut req = Request::builder().method(Method::POST).uri("/auth/logout");
    if let Some(o) = origin {
        req = req.header(header::ORIGIN, o);
    }
    if let Some(s) = session {
        req = req.header(header::COOKIE, format!("{COOKIE}={s}"));
    }
    req.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn logout_refuses_get() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    let res = app
        .response(get("/auth/logout", &[(COOKIE, &session)]))
        .await;
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(set_cookie(&res, COOKIE).is_none());
    assert_eq!(session_count(&app).await, 1);
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
}

#[tokio::test]
async fn logout_refuses_a_foreign_origin() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    for origin in [
        Some("https://evil.test"),
        Some("null"),
        Some("https://santa.test.evil.test"),
        None,
    ] {
        let res = app.response(logout(origin, Some(&session))).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin:?}");
        assert!(set_cookie(&res, COOKIE).is_none());
    }
    assert_eq!(session_count(&app).await, 1);
    assert_eq!(me(&app, &session).await.0, StatusCode::OK);
}

#[tokio::test]
async fn logout_ends_the_session_and_redirects_to_the_provider() {
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    let other = sign_in(&app, &provider).await;
    let id_token =
        sqlx::query_scalar::<_, String>("SELECT id_token FROM sessions WHERE id_hash = ?")
            .bind(hex::encode(Sha256::digest(session.as_bytes())))
            .fetch_one(&app.state.pool)
            .await
            .unwrap();

    let res = app.response(logout(Some(ORIGIN), Some(&session))).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let to = location(&res);
    assert!(
        to.starts_with(&format!("{}/logout?", provider.issuer())),
        "{to}"
    );
    let q = query_of(&to);
    assert_eq!(q["id_token_hint"], id_token);
    assert_eq!(q["post_logout_redirect_uri"], format!("{ORIGIN}/"));
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");

    let cleared = set_cookie(&res, COOKIE).expect("session cookie cleared");
    assert_eq!(cookie_value(&cleared), "");
    let attrs = attributes(&cleared);
    for expected in ["Max-Age=0", "Path=/", "Secure", "HttpOnly", "SameSite=Lax"] {
        assert!(
            attrs.iter().any(|a| a == expected),
            "{expected} in {cleared}"
        );
    }

    // Only that session ended.
    assert_eq!(session_count(&app).await, 1);
    assert_eq!(me(&app, &session).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(me(&app, &other).await.0, StatusCode::OK);
}

#[tokio::test]
async fn logout_without_end_session_endpoint_or_session_goes_home() {
    let provider = Provider::start_with(false).await;
    let app = oidc_app(&provider).await;
    let session = sign_in(&app, &provider).await;
    let res = app.response(logout(Some(ORIGIN), Some(&session))).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&res), "/");
    assert_eq!(session_count(&app).await, 0);

    // Nobody signed in: nothing to tell the provider.
    let provider = Provider::start().await;
    let app = oidc_app(&provider).await;
    for cookie in [None, Some("inconnu")] {
        let res = app.response(logout(Some(ORIGIN), cookie)).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&res), "/");
    }
}

#[tokio::test]
async fn logout_still_ends_the_local_session_when_the_provider_is_gone() {
    let provider = Provider::silent().await;
    let app = oidc_app(&provider).await;
    // A session from before the outage, the provider never discovered since
    // this process started.
    let secret = "a".repeat(64);
    sqlx::query(
        "INSERT INTO sessions (id_hash, sub, email, name, is_admin, access_token, refresh_token, id_token, access_expires_at, expires_at, created_at)
         VALUES (?, '7', 'alice@x.fr', 'Alice', 0, 'at', 'rt', 'idt', ?, ?, ?)",
    )
    .bind(hex::encode(Sha256::digest(secret.as_bytes())))
    .bind(app.clock.now() + Duration::seconds(300))
    .bind(app.clock.now() + Duration::days(30))
    .bind(app.clock.now())
    .execute(&app.state.pool)
    .await
    .unwrap();
    assert_eq!(me(&app, &secret).await.0, StatusCode::OK);

    let res = app.response(logout(Some(ORIGIN), Some(&secret))).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&res), "/");
    assert_eq!(session_count(&app).await, 0);
}

// ------------------------------------------------------------ dev bypass

#[tokio::test]
async fn without_a_provider_the_auth_routes_stay_harmless() {
    // The fake sessions of the API tests, like the development bypass: no
    // provider is configured.
    let app = TestApp::new().await;
    let res = app.response(get("/auth/login?next=/joueurs", &[])).await;
    assert_eq!(res.status(), StatusCode::FOUND);
    assert_eq!(location(&res), "/joueurs");
    let res = app.response(get("/auth/login?next=//evil.test", &[])).await;
    assert_eq!(location(&res), "/");
    let res = app
        .response(get("/auth/callback?code=x&state=y", &[]))
        .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = app.response(logout(Some(ORIGIN), None)).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&res), "/");
    let res = app.response(get("/auth/inconnu", &[])).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}
