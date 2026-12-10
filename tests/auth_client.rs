use secret_santa::auth::{AuthClient, AuthError, DevAuthClient, DirectoryClient};
use secret_santa::config::DevUser;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DIRECTORY_TOKEN: &str = "jeton-d-annuaire-de-test-0123456789abcdef";

fn directory_client(server: &MockServer) -> DirectoryClient {
    DirectoryClient::new(server.uri(), Some(DIRECTORY_TOKEN.to_string()))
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
    let client = DirectoryClient::new(server.uri(), None);
    assert_eq!(
        client.list_users("santa").await,
        Err(AuthError::DirectoryNotConfigured)
    );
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
    // Pas de jeton en développement : l'annuaire de dev répond quand même.
    assert_eq!(client.list_users("santa").await.unwrap().len(), 1);
}
