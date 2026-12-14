mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::TestApp;
use secret_santa::{clock::Clock, services::scheduler};
use serde_json::{Value, json};

/// An edition drawn between Alice, Bob and Chloe; the reveal is 30 days away.
/// Dan has a history (a gift from last year) but does not play this year.
async fn drawn(reveal_in: Duration) -> (TestApp, String, Vec<String>) {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let tokens: Vec<_> = ["Alice", "Bob", "Chloe"]
        .iter()
        .enumerate()
        .map(|(i, p)| app.login(10 + i as i64, p, false))
        .collect();
    let dan = app.login(20, "Dan", false);
    app.get("/api/me", &dan).await;
    let dan_id = app.player_id("Dan").await;
    sqlx::query("INSERT INTO gifts (player_id, year, description, created_at) VALUES (?, 2025, 'Livre', '2025-12-25T00:00:00Z')")
        .bind(dan_id)
        .execute(&app.state.pool)
        .await
        .unwrap();

    let now = app.clock.now();
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({
                "budgetEur": 30,
                "deadline": (now + Duration::days(5)).to_rfc3339(),
                "revealAt": (now + reveal_in).to_rfc3339(),
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(body["revealAt"].is_string());
    for t in &tokens {
        app.put(
            "/api/editions/current/registration",
            t,
            json!({ "participating": true }),
        )
        .await;
    }
    let (status, _) = app
        .post("/api/admin/editions/current/draw", &admin, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    app.settle().await;
    app.mailer.sent.lock().unwrap().clear();
    (app, admin, tokens)
}

fn bought(players: &Value, pseudo: &str) -> Option<bool> {
    players
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["pseudo"] == pseudo)
        .map(|p| p["giftBought"].as_bool().unwrap())
}

#[tokio::test]
async fn a_giver_confirms_and_takes_back_their_gift() {
    let (app, admin, tokens) = drawn(Duration::days(30)).await;
    let alice = &tokens[0];

    let (_, view) = app.get("/api/editions/current", alice).await;
    assert_eq!(view["myGiftBought"], false);

    let (status, view) = app
        .put(
            "/api/editions/current/gift-bought",
            alice,
            json!({ "bought": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["myGiftBought"], true);

    let (_, players) = app.get("/api/players", &tokens[1]).await;
    assert_eq!(bought(&players, "Alice"), Some(true));
    assert_eq!(bought(&players, "Bob"), Some(false));

    let (_, view) = app
        .put(
            "/api/editions/current/gift-bought",
            alice,
            json!({ "bought": false }),
        )
        .await;
    assert_eq!(view["myGiftBought"], false);

    // The admin does not play: nothing to confirm.
    let (_, view) = app.get("/api/editions/current", &admin).await;
    assert!(view["myGiftBought"].is_null());
    let (status, _) = app
        .put(
            "/api/editions/current/gift-bought",
            &admin,
            json!({ "bought": true }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_participants_page_lists_this_edition_only() {
    let (app, _, tokens) = drawn(Duration::days(30)).await;
    let (_, players) = app.get("/api/players", &tokens[0]).await;
    let mut names: Vec<_> = players
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pseudo"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    // Neither Dan (a gift last year, not registered) nor the admin.
    assert_eq!(names, ["Alice", "Bob", "Chloe"]);
}

#[tokio::test]
async fn nothing_to_confirm_before_the_draw() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let now = app.clock.now();
    app.post(
        "/api/admin/editions",
        &admin,
        json!({ "budgetEur": 30, "deadline": (now + Duration::days(5)).to_rfc3339() }),
    )
    .await;
    let (status, _) = app
        .put(
            "/api/editions/current/gift-bought",
            &admin,
            json!({ "bought": true }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reminder_fifteen_days_before_the_reveal_to_those_who_have_not_confirmed() {
    let (app, _, tokens) = drawn(Duration::days(30)).await;
    app.put(
        "/api/editions/current/gift-bought",
        &tokens[0],
        json!({ "bought": true }),
    )
    .await;

    // 16 days left: too early.
    app.clock.advance(Duration::days(14));
    scheduler::tick(&app.state).await.unwrap();
    app.settle().await;
    assert!(app.mailer.sent.lock().unwrap().is_empty());

    // 15 days left, to the minute. Sent once.
    app.clock.advance(Duration::days(1));
    scheduler::tick(&app.state).await.unwrap();
    scheduler::tick(&app.state).await.unwrap();
    app.settle().await;
    let sent = app.mailer.sent.lock().unwrap().clone();
    let mut to: Vec<_> = sent.iter().map(|m| m.to.clone()).collect();
    to.sort();
    assert_eq!(to, ["bob@x.fr", "chloe@x.fr"]);
    assert!(sent.iter().all(|m| m.subject.contains("15 jours")));
    assert!(sent[0].text.contains("01/12/2026 à 13h00"));
}

#[tokio::test]
async fn no_reminder_when_the_reveal_is_already_closer_than_fifteen_days() {
    let (app, _, _) = drawn(Duration::days(10)).await;
    scheduler::tick(&app.state).await.unwrap();
    app.clock.advance(Duration::days(3));
    scheduler::tick(&app.state).await.unwrap();
    app.settle().await;
    assert!(app.mailer.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_reveal_date_is_validated_and_stays_editable_after_the_draw() {
    let (app, admin, _) = drawn(Duration::days(30)).await;
    let now = app.clock.now();

    // Budget and deadline are frozen by the draw.
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "budgetEur": 40 }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("EDITION_DRAWN"))
    );

    let later = now + Duration::days(40);
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "revealAt": later.to_rfc3339() }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(body["revealAt"].as_str().unwrap()).unwrap(),
        later
    );

    // Not before the end of registrations.
    let (status, body) = app
        .patch(
            "/api/admin/editions/current",
            &admin,
            json!({ "revealAt": (now + Duration::days(2)).to_rfc3339() }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_REVEAL"))
    );
}

#[tokio::test]
async fn creation_refuses_a_reveal_before_the_deadline() {
    let app = TestApp::new().await;
    let admin = app.login(1, "Nathan", true);
    let now = app.clock.now();
    let (status, body) = app
        .post(
            "/api/admin/editions",
            &admin,
            json!({
                "budgetEur": 30,
                "deadline": (now + Duration::days(5)).to_rfc3339(),
                "revealAt": (now + Duration::days(4)).to_rfc3339(),
            }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_REVEAL"))
    );
}
