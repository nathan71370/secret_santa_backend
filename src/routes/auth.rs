//! `/auth/*`: sign-in and sign-out by OpenID Connect. Served on the same
//! origin as the front end and the API, so the session cookie never leaves it.
//!
//! - `GET /auth/login?next=<local path>` starts the authorization code flow;
//! - `GET /auth/callback` finishes it, opens the session, returns to `next`;
//! - `POST /auth/logout` ends the session here, then at the provider.

use super::extract::{check_origin, cookie_value};
use crate::{
    config::Config,
    error::ApiError,
    oidc::{OidcError, Refusal, Transaction},
    sessions::SESSION_LIFETIME,
    state::AppState,
};
use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// How long a sign-in may take between `/auth/login` and `/auth/callback`.
const TRANSACTION_SECONDS: i64 = 600;
const MAX_NEXT_LENGTH: usize = 1024;

/// Where to go after sign-in: a path of this application, nothing else.
///
/// Accepted: one leading slash, no `//` anywhere (query included), no
/// backslash, no control character. Anything else, and the `/auth/` routes themselves, becomes `/`.
/// The result is percent-encoded and safe to use as a `Location`.
pub fn sanitize_next(raw: Option<&str>) -> String {
    const HOME: &str = "/";
    let Some(raw) = raw else {
        return HOME.into();
    };
    let path = raw.split(['?', '#']).next().unwrap_or_default();
    if raw.len() > MAX_NEXT_LENGTH
        || !raw.starts_with('/')
        || raw.contains("//")
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
        || is_auth_path(path)
    {
        return HOME.into();
    }
    // Second opinion from a URL parser: resolved against a placeholder
    // origin, the result must still be on that origin.
    let base = url::Url::parse("http://local.invalid/").expect("URL de base");
    match base.join(raw) {
        Ok(url) if url.origin() == base.origin() => {
            let mut next = url.path().to_string();
            if let Some(q) = url.query() {
                next.push('?');
                next.push_str(q);
            }
            if let Some(f) = url.fragment() {
                next.push('#');
                next.push_str(f);
            }
            // Dot segments are resolved by now: look again.
            if next.contains("//") || is_auth_path(url.path()) {
                HOME.into()
            } else {
                next
            }
        }
        _ => HOME.into(),
    }
}

/// Coming back to the sign-in routes themselves would only loop.
fn is_auth_path(path: &str) -> bool {
    path == "/auth" || path.starts_with("/auth/")
}

/// `name=value` with the attributes every cookie of this module shares.
/// `__Host-` names (https) require `Secure`, `Path=/` and no `Domain`.
fn cookie(config: &Config, name: &str, value: &str, max_age: i64) -> HeaderValue {
    let secure = if config.secure_cookies() {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::from_str(&format!(
        "{name}={value}; HttpOnly{secure}; SameSite=Lax; Path=/; Max-Age={max_age}"
    ))
    .expect("cookie ASCII")
}

fn redirect(status: StatusCode, to: &str) -> Response {
    let location = HeaderValue::from_str(to).unwrap_or(HeaderValue::from_static("/"));
    let mut res = status.into_response();
    res.headers_mut().insert(header::LOCATION, location);
    no_store(res)
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// A plain page for the person in front of the browser: these routes are
/// navigated to, not fetched. Nothing from the request is echoed.
fn page(status: StatusCode, title: &str, message: &str, retry: bool) -> Response {
    let action = if retry {
        r#"<p><a href="/auth/login">Réessayer</a></p>"#
    } else {
        ""
    };
    let body = format!(
        r#"<!doctype html>
<html lang="fr">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>{title} · Secret Santa</title>
<style>
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; font: 16px/1.5 system-ui, sans-serif; background: #070d1a; color: #e8eef8; }}
main {{ max-width: 34rem; padding: 2rem; text-align: center; }}
h1 {{ font-size: 1.5rem; }}
a {{ color: #f3d08a; }}
</style>
</head>
<body>
<main>
<h1>{title}</h1>
<p>{message}</p>
{action}
</main>
</body>
</html>
"#
    );
    let mut res = (status, body).into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    no_store(res)
}

fn unavailable_page() -> Response {
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        "Connexion indisponible",
        "Le service d'identité ne répond pas. Réessaie dans un instant.",
        true,
    )
}

fn expired_page() -> Response {
    page(
        StatusCode::BAD_REQUEST,
        "Connexion expirée",
        "Cette tentative de connexion a expiré ou vient d'un autre navigateur. Recommence depuis le début.",
        true,
    )
}

fn refusal_page(refusal: Refusal) -> Response {
    let message = match refusal {
        Refusal::Subject => {
            "Le service d'identité n'a pas transmis un identifiant de compte numérique : ce Secret Santa ne peut pas retrouver ta fiche. Préviens l'administrateur."
        }
        Refusal::MissingEmail => {
            "Le service d'identité n'a pas transmis ton adresse e-mail, indispensable ici pour t'envoyer le résultat du tirage. Préviens l'administrateur."
        }
        Refusal::UnverifiedEmail => {
            "Ton adresse e-mail n'est pas vérifiée auprès du service d'identité. Vérifie-la, puis reconnecte-toi."
        }
        Refusal::MissingName => {
            "Le service d'identité n'a pas transmis ton nom. Préviens l'administrateur."
        }
    };
    page(StatusCode::FORBIDDEN, "Connexion refusée", message, false)
}

fn encode_transaction(tx: &Transaction) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(tx).expect("transaction sérialisable"))
}

fn decode_transaction(raw: &str) -> Option<Transaction> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(raw).ok()?).ok()
}

/// Comparison that does not stop at the first differing byte.
fn same(a: &str, b: &str) -> bool {
    Sha256::digest(a.as_bytes()) == Sha256::digest(b.as_bytes())
}

#[derive(Deserialize)]
struct LoginQuery {
    next: Option<String>,
}

async fn login(State(state): State<AppState>, Query(query): Query<LoginQuery>) -> Response {
    let next = sanitize_next(query.next.as_deref());
    let Some(sessions) = &state.sessions else {
        // Development bypass: everyone is already signed in.
        return redirect(StatusCode::FOUND, &next);
    };
    let (url, transaction) = match sessions.oidc().authorize(next).await {
        Ok(started) => started,
        Err(e) => {
            tracing::warn!(error = %e, "sign-in cannot start");
            return unavailable_page();
        }
    };
    // The transaction (state, nonce, PKCE verifier, destination) stays in
    // this browser, in a cookie scripts cannot read and no other site can
    // set (`__Host-`): the callback is only accepted from the browser that
    // started the sign-in.
    let mut res = redirect(StatusCode::FOUND, url.as_str());
    res.headers_mut().append(
        header::SET_COOKIE,
        cookie(
            &state.config,
            state.config.login_cookie(),
            &encode_transaction(&transaction),
            TRANSACTION_SECONDS,
        ),
    );
    res
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(sessions) = &state.sessions else {
        return ApiError::not_found("Ressource introuvable.").into_response();
    };
    let config = &state.config;
    // Whatever happens next, the transaction is used up.
    let finish = |mut res: Response| {
        res.headers_mut().append(
            header::SET_COOKIE,
            cookie(config, config.login_cookie(), "", 0),
        );
        res
    };

    let Some(transaction) =
        cookie_value(&headers, config.login_cookie()).and_then(|raw| decode_transaction(&raw))
    else {
        return finish(expired_page());
    };
    match &query.state {
        Some(s) if same(s, &transaction.state) => {}
        _ => return finish(expired_page()),
    }
    // RFC 9207: when the provider names itself in the response, it must be
    // the one this sign-in was sent to.
    if let Some(iss) = &query.iss
        && iss != sessions.oidc().issuer()
    {
        tracing::warn!("sign-in callback names another issuer");
        return finish(expired_page());
    }
    if let Some(error) = &query.error {
        tracing::info!(%error, "sign-in refused by the provider");
        return finish(page(
            StatusCode::FORBIDDEN,
            "Connexion refusée",
            "Le service d'identité n'a pas ouvert la connexion : la demande a été annulée, ou cette application ne t'est pas ouverte.",
            true,
        ));
    }
    let Some(code) = query.code.filter(|c| !c.is_empty()) else {
        return finish(expired_page());
    };

    let (identity, tokens) = match sessions.oidc().exchange(code, &transaction).await {
        Ok(signed_in) => signed_in,
        Err(OidcError::Unavailable(detail)) => {
            tracing::warn!(%detail, "sign-in: provider unavailable");
            return finish(unavailable_page());
        }
        Err(OidcError::Refused(refusal)) => {
            tracing::warn!(?refusal, "sign-in: identity refused");
            return finish(refusal_page(refusal));
        }
        Err(e @ (OidcError::CodeRefused(_) | OidcError::InvalidToken(_))) => {
            tracing::warn!(error = %e, "sign-in: answer of the provider refused");
            return finish(page(
                StatusCode::BAD_GATEWAY,
                "Connexion impossible",
                "La réponse du service d'identité n'a pas pu être vérifiée. Recommence ; si cela persiste, préviens l'administrateur.",
                true,
            ));
        }
    };

    // A new sign-in replaces the session this browser may still hold.
    if let Some(previous) = cookie_value(&headers, config.session_cookie())
        && let Err(e) = sessions.end(&previous).await
    {
        tracing::warn!(error = %e, "previous session not removed");
    }
    let token = match sessions.create(&identity, &tokens).await {
        Ok(token) => token,
        Err(e) => {
            tracing::error!(error = %e, "session not saved");
            return finish(unavailable_page());
        }
    };
    let mut res = redirect(StatusCode::FOUND, &sanitize_next(Some(&transaction.next)));
    res.headers_mut().append(
        header::SET_COOKIE,
        cookie(
            config,
            config.session_cookie(),
            &token,
            SESSION_LIFETIME.num_seconds(),
        ),
    );
    finish(res)
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    // Same rule as every write of the API: the request must come from the
    // application's own pages.
    check_origin(&headers, &state.config.app_url)?;
    let config = &state.config;
    let mut to = "/".to_string();
    if let Some(sessions) = &state.sessions
        && let Some(token) = cookie_value(&headers, config.session_cookie())
        && let Some(id_token) = sessions.end(&token).await?
        && let Some(url) = sessions.oidc().end_session_url(&id_token).await
    {
        to = url.into();
    }
    let mut res = redirect(StatusCode::SEE_OTHER, &to);
    res.headers_mut().append(
        header::SET_COOKIE,
        cookie(config, config.session_cookie(), "", 0),
    );
    Ok(res)
}

async fn not_found() -> ApiError {
    ApiError::not_found("Ressource introuvable.")
}

async fn method_not_allowed() -> ApiError {
    ApiError::MethodNotAllowed
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/login", get(login))
        .route("/callback", get(callback))
        .route("/logout", post(logout))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
}
