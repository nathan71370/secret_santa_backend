mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use chrono::Duration;
use common::TestApp;
use serde_json::json;
use std::sync::atomic::Ordering;

fn in_days(app: &TestApp, days: i64) -> String {
    use secret_santa::clock::Clock;
    (app.clock.now() + Duration::days(days)).to_rfc3339()
}

async fn open_edition(app: &TestApp, admin: &str) -> serde_json::Value {
    let (status, body) = app
        .post(
            "/api/admin/editions",
            admin,
            json!({ "budgetEur": 30, "deadline": in_days(app, 20) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

#[tokio::test]
async fn aucune_edition_renvoie_null() {
    let app = TestApp::new().await;
    let t = app.login(1, "Alice", false);
    let (status, body) = app.get("/api/editions/current", &t).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_null());
}

#[tokio::test]
async fn l_admin_cree_l_edition_et_l_annonce_part_a_tous() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    app.add_sso_user(2, "Bob");
    app.add_sso_user(3, "Chloe");

    let body = open_edition(&app, &admin).await;
    assert_eq!(body["year"], 2026);
    assert_eq!(body["status"], "open");
    assert_eq!(body["budgetEur"], 30);
    assert_eq!(body["participants"], json!([]));

    app.settle().await;
    for email in ["nathan@x.fr", "bob@x.fr", "chloe@x.fr"] {
        let mails = app.mails_to(email);
        assert_eq!(mails.len(), 1, "annonce pour {email}");
        assert!(mails[0].subject.contains("inscriptions sont ouvertes"));
    }
}

#[tokio::test]
async fn creation_refusee_aux_non_admins_et_validee() {
    let app = TestApp::new().await;
    let pote = app.login(2, "Bob", false);
    let (status, _) = app
        .post(
            "/api/admin/editions",
            &pote,
            json!({ "budgetEur": 30, "deadline": in_days(&app, 5) }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let admin = app.login(1, "Nathan", true);
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 30, "deadline": in_days(&app, -1) }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_DEADLINE"))
    );
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 0, "deadline": in_days(&app, 5) }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_BUDGET"))
    );

    open_edition(&app, &admin).await;
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 30, "deadline": in_days(&app, 5) }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("EDITION_EXISTS"))
    );
}

#[tokio::test]
async fn creation_impossible_si_le_sso_est_injoignable() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    app.get("/api/me", &admin).await; // session mise en place avant la panne
    app.auth.down.store(true, Ordering::SeqCst);
    let (status, _) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 30, "deadline": in_days(&app, 5) }),
        )
        .await;
    // La session elle-même n'est plus vérifiable : échec fermé (503, the
    // session is neither ended nor let through).
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn un_joueur_s_inscrit_puis_change_d_avis() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let bob = app.login(2, "Bob", false);
    open_edition(&app, &admin).await;

    let (status, body) = app
        .put(
            "/api/editions/current/registration",
            &bob,
            json!({ "participating": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["myRegistration"], true);
    assert_eq!(
        body["participants"],
        json!([{ "playerId": app.player_id("Bob").await, "pseudo": "Bob", "avatarUrl": null }])
    );

    let (_, body) = app
        .put(
            "/api/editions/current/registration",
            &bob,
            json!({ "participating": false }),
        )
        .await;
    assert_eq!(body["myRegistration"], false);
    assert_eq!(body["participants"], json!([]));

    let (_, body) = app.get("/api/editions/current", &admin).await;
    assert_eq!(body["myRegistration"], serde_json::Value::Null);
}

#[tokio::test]
async fn inscriptions_closes_apres_la_deadline() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let bob = app.login(2, "Bob", false);
    open_edition(&app, &admin).await;
    app.clock.advance(Duration::days(21));
    let (status, body) = app
        .put(
            "/api/editions/current/registration",
            &bob,
            json!({ "participating": true }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("REGISTRATION_CLOSED"))
    );
}

#[tokio::test]
async fn inscription_sans_edition_404() {
    let app = TestApp::new().await;
    let bob = app.login(2, "Bob", false);
    let (status, _) = app
        .put(
            "/api/editions/current/registration",
            &bob,
            json!({ "participating": true }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ecriture_sans_origin_refusee() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    open_edition(&app, &admin).await;
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/editions/current/registration")
        .header(header::COOKIE, format!("{}={admin}", common::COOKIE))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://tierlistrr.limperiam.com")
        .body(Body::from(json!({ "participating": true }).to_string()))
        .unwrap();
    let (status, _) = app.send(req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn l_admin_voit_l_annuaire_et_repond_a_la_place_d_un_joueur() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    app.add_sso_user(2, "Bob");
    app.add_sso_user(3, "Chloe");
    open_edition(&app, &admin).await;

    let (status, body) = app.get("/api/admin/sso-users", &admin).await;
    assert_eq!(status, StatusCode::OK);
    let pseudos: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["pseudo"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(pseudos, ["Bob", "Chloe", "Nathan"]);
    assert!(
        body.as_array()
            .unwrap()
            .iter()
            .all(|u| u["registration"].is_null())
    );

    let chloe = app.player_id("Chloe").await;
    let (status, _) = app
        .put(
            &format!("/api/admin/editions/current/registrations/{chloe}"),
            &admin,
            json!({ "participating": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = app.get("/api/admin/sso-users", &admin).await;
    let row = body
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["pseudo"] == "Chloe")
        .unwrap();
    assert_eq!(
        (
            row["registration"].as_bool(),
            row["answeredByAdmin"].as_bool()
        ),
        (Some(true), Some(true))
    );
    assert_eq!(row["email"], "chloe@x.fr");

    let (status, _) = app
        .put(
            &format!("/api/admin/editions/current/registrations/{chloe}"),
            &admin,
            json!({ "participating": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = app.get("/api/admin/sso-users", &admin).await;
    let row = body
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["pseudo"] == "Chloe")
        .unwrap();
    assert!(row["registration"].is_null());
}

#[tokio::test]
async fn un_compte_retire_du_sso_disparait_de_l_annuaire() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    app.add_sso_user(2, "Bob");
    app.get("/api/admin/sso-users", &admin).await;
    app.auth.users.lock().unwrap().retain(|u| u.user_id != 2);
    let (_, body) = app.get("/api/admin/sso-users", &admin).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn l_admin_modifie_budget_et_deadline() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    open_edition(&app, &admin).await;
    let new_deadline = in_days(&app, 30);
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "budgetEur": 40, "deadline": new_deadline }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["budgetEur"], 40);
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(body["deadline"].as_str().unwrap()).unwrap(),
        chrono::DateTime::parse_from_rfc3339(&new_deadline).unwrap()
    );
}

#[tokio::test]
async fn patch_invalide_ne_modifie_rien() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    open_edition(&app, &admin).await;
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "budgetEur": 50, "deadline": in_days(&app, -1) }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_DEADLINE"))
    );
    let (_, body) = app.get("/api/editions/current", &admin).await;
    assert_eq!(body["budgetEur"], 30);
}

#[tokio::test]
async fn corps_json_invalide_renvoie_une_erreur_json() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    open_edition(&app, &admin).await;
    let (status, body) = app
        .put(
            "/api/editions/current/registration",
            &admin,
            json!({ "participating": "oui" }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_BODY"))
    );
    let (status, body) = app
        .post("/api/admin/editions", &admin, json!({ "budgetEur": 30 }))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_BODY"))
    );
}

#[tokio::test]
async fn deadline_apres_le_31_decembre_refusee() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 30, "deadline": "2027-01-03T12:00:00Z" }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_DEADLINE"))
    );
    assert_eq!(
        body["message"],
        "La deadline doit tomber avant le 1er janvier."
    );

    // 31 décembre 23h30 à Paris : encore l'année de l'édition.
    open_edition(&app, &admin).await;
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "deadline": "2026-12-31T22:30:00Z" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 1er janvier 0h00 à Paris (23h00 UTC) : déjà trop tard.
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "deadline": "2026-12-31T23:00:00Z" }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_DEADLINE"))
    );
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "deadline": "2027-01-03T12:00:00Z" }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_DEADLINE"))
    );
}

#[tokio::test]
async fn inscription_refusee_des_que_l_edition_n_est_plus_ouverte() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let bob = app.login(2, "Bob", false);
    open_edition(&app, &admin).await;
    // Le tirage vient de passer, deadline encore future : l'écriture doit échouer.
    sqlx::query("UPDATE editions SET status = 'drawn'")
        .execute(&app.state.pool)
        .await
        .unwrap();
    let (status, body) = app
        .put(
            "/api/editions/current/registration",
            &bob,
            json!({ "participating": true }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("REGISTRATION_CLOSED"))
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM registrations")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

// --- Annuaire lu avec le jeton de service ---
//
// Le jeton ouvre l'annuaire quelle que soit la personne connectée : rien ne
// doit le faire lire pour quelqu'un qui n'a pas passé le contrôle d'admin.

#[tokio::test]
async fn un_non_admin_ne_declenche_jamais_la_lecture_de_l_annuaire() {
    let app = TestApp::new().await;
    let pote = app.login(2, "Bob", false);

    let (status, _) = app.get("/api/admin/sso-users", &pote).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = app.get("/api/admin/players", &pote).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = app
        .post(
            "/api/admin/editions",
            &pote,
            json!({ "budgetEur": 30, "deadline": in_days(&app, 10) }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // La liste des joueurs est ouverte à tous, mais seul un admin la fait
    // précéder d'une relecture de l'annuaire.
    let (status, _) = app.get("/api/players", &pote).await;
    assert_eq!(status, StatusCode::OK);
    // Sans session du tout.
    let (status, _) = app.get("/api/admin/sso-users", "inconnu").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    assert_eq!(app.auth.directory_reads.load(Ordering::SeqCst), 0);

    let admin = app.login(1, "Nathan", true);
    let (status, _) = app.get("/api/admin/sso-users", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(app.auth.directory_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sans_jeton_d_annuaire_erreur_claire_sur_l_annuaire_seulement() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    app.auth
        .directory_unconfigured
        .store(true, Ordering::SeqCst);

    let (status, body) = app.get("/api/admin/sso-users", &admin).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "DIRECTORY_NOT_CONFIGURED");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("AUTH_DIRECTORY_TOKEN")
    );

    // Créer une édition sans annuaire enverrait l'annonce à une liste
    // périmée : refusé de la même façon, rien n'est créé.
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({ "budgetEur": 30, "deadline": in_days(&app, 10) }),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "DIRECTORY_NOT_CONFIGURED");
    let (_, current) = app.get("/api/editions/current", &admin).await;
    assert!(current.is_null() || current.get("id").is_none());

    // Le reste du site ne dépend pas du jeton.
    let (status, _) = app.get("/api/me", &admin).await;
    assert_eq!(status, StatusCode::OK);
    let (status, players) = app.get("/api/players", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(players.is_array());
    let (status, _) = app.get("/api/admin/players", &admin).await;
    assert_eq!(status, StatusCode::OK);
}
