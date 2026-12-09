use secret_santa::auth::{AuthClient, AuthError, DevAuthClient, HttpAuthClient};
use secret_santa::config::DevUser;
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn session_body() -> serde_json::Value {
    json!({ "userId": 7, "email": "Alice@X.fr", "pseudo": "Alice", "isAdmin": false, "groups": ["potes"], "apps": ["santa", "dashboard"] })
}

#[tokio::test]
async fn session_valide_relaie_le_cookie_et_est_mise_en_cache() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/session"))
        .and(header("cookie", "lim_session=tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_body()))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    let s = client.session("tok").await.unwrap().unwrap();
    assert_eq!(
        (s.user_id, s.pseudo.as_str(), s.is_admin),
        (7, "Alice", false)
    );
    assert_eq!(s.apps, ["santa", "dashboard"]);
    assert_eq!(s.avatar_path, None);
    // Deuxième appel servi par le cache : `expect(1)` est vérifié à la fin du test.
    assert!(client.session("tok").await.unwrap().is_some());
}

#[tokio::test]
async fn cache_expire() {
    let server = MockServer::start().await;
    Mock::given(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_body()))
        .expect(2)
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::ZERO, None);
    client.session("tok").await.unwrap();
    client.session("tok").await.unwrap();
}

#[tokio::test]
async fn session_inconnue_donne_none() {
    let server = MockServer::start().await;
    Mock::given(path("/api/session"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({ "error": "NOT_AUTHENTICATED" })),
        )
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    assert_eq!(client.session("tok").await, Ok(None));
}

#[tokio::test]
async fn erreur_serveur_ou_reponse_illisible_donne_unavailable() {
    let server = MockServer::start().await;
    Mock::given(path("/api/session"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    assert!(matches!(
        client.session("a").await,
        Err(AuthError::Unavailable(_))
    ));

    let server = MockServer::start().await;
    Mock::given(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_string("pas du json"))
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    assert!(matches!(
        client.session("a").await,
        Err(AuthError::Unavailable(_))
    ));
}

#[tokio::test]
async fn sso_injoignable_donne_unavailable() {
    let client = HttpAuthClient::new("http://127.0.0.1:1", Duration::from_secs(60), None);
    assert!(matches!(
        client.session("a").await,
        Err(AuthError::Unavailable(_))
    ));
}

const DIRECTORY_TOKEN: &str = "jeton-d-annuaire-de-test-0123456789abcdef";

fn directory_client(server: &MockServer) -> HttpAuthClient {
    HttpAuthClient::new(
        server.uri(),
        Duration::from_secs(60),
        Some(DIRECTORY_TOKEN.to_string()),
    )
}

#[tokio::test]
async fn list_users_filtre_par_app_et_presente_le_jeton_de_service() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/admin/users"))
        .and(query_param("app", "santa"))
        .and(header(
            "authorization",
            format!("Bearer {DIRECTORY_TOKEN}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "users": [
            { "userId": 1, "email": "a@x.fr", "pseudo": "A", "avatarPath": "/avatars/1.jpg" },
            { "userId": 2, "email": "b@x.fr", "pseudo": "B", "avatarPath": null },
            { "userId": 3, "email": "c@x.fr", "pseudo": "C" }
        ] })))
        .mount(&server)
        .await;
    let users = directory_client(&server).list_users("santa").await.unwrap();
    assert_eq!(
        users.iter().map(|u| u.user_id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        users
            .iter()
            .map(|u| u.avatar_path.as_deref())
            .collect::<Vec<_>>(),
        [Some("/avatars/1.jpg"), None, None]
    );
}

#[tokio::test]
async fn list_users_n_envoie_aucun_cookie() {
    let server = MockServer::start().await;
    Mock::given(path("/api/admin/users"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "users": [] })))
        .mount(&server)
        .await;
    directory_client(&server).list_users("santa").await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].headers.contains_key("cookie"));
}

#[tokio::test]
async fn list_users_sans_jeton_configure_n_appelle_pas_le_sso() {
    let server = MockServer::start().await;
    Mock::given(path("/api/admin/users"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "users": [] })))
        .expect(0)
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    assert_eq!(
        client.list_users("santa").await,
        Err(AuthError::DirectoryNotConfigured)
    );
}

#[tokio::test]
async fn sans_jeton_d_annuaire_les_sessions_marchent_toujours() {
    let server = MockServer::start().await;
    Mock::given(path("/api/session"))
        .and(header("cookie", "lim_session=tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_body()))
        .mount(&server)
        .await;
    let client = HttpAuthClient::new(server.uri(), Duration::from_secs(60), None);
    assert!(client.session("tok").await.unwrap().is_some());
}

#[tokio::test]
async fn list_users_jeton_refuse_par_le_sso() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(path("/api/admin/users"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        assert_eq!(
            directory_client(&server).list_users("santa").await,
            Err(AuthError::Forbidden)
        );
    }
}

#[tokio::test]
async fn list_users_limite_ou_en_panne_donne_unavailable() {
    for status in [429, 500] {
        let server = MockServer::start().await;
        Mock::given(path("/api/admin/users"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        assert!(matches!(
            directory_client(&server).list_users("santa").await,
            Err(AuthError::Unavailable(_))
        ));
    }
}

#[tokio::test]
async fn client_de_dev() {
    let client = DevAuthClient::new(DevUser {
        email: "moi@x.fr".into(),
        pseudo: "Moi".into(),
        is_admin: true,
    });
    let s = client.session("peu importe").await.unwrap().unwrap();
    assert!(s.is_admin);
    assert_eq!(s.apps, ["santa"]);
    // Pas de jeton en développement : l'annuaire de dev répond quand même.
    assert_eq!(client.list_users("santa").await.unwrap().len(), 1);
}
