use crate::auth::SsoUser;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Player {
    pub id: i64,
    pub email: String,
    pub sso_user_id: Option<i64>,
    pub pseudo: String,
    pub has_access: bool,
    /// Relatif à l'origine publique du SSO (`/avatars/3.jpg`).
    pub avatar_path: Option<String>,
}

impl Player {
    pub fn avatar_url(&self, auth_public_url: &str) -> Option<String> {
        avatar_url(auth_public_url, self.avatar_path.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct PlayerRef {
    pub player_id: i64,
    pub pseudo: String,
    /// URL absolue de la photo, servie par le SSO au navigateur connecté.
    /// Les requêtes lisent ici `avatar_path`, que `resolve_avatars` complète.
    pub avatar_url: Option<String>,
}

pub const COLS: &str = "id, email, sso_user_id, pseudo, has_access, avatar_path";

/// Colonnes d'un `PlayerRef` sur l'alias `p` : à passer ensuite par `resolve_avatars`.
pub const REF_COLS: &str = "p.id AS player_id, p.pseudo, p.avatar_path AS avatar_url";

/// Seul un chemin relatif à la racine est accepté : la photo doit rester sur
/// l'origine du SSO, jamais pointer vers un autre hôte (`//`, `https:`…).
fn clean_avatar_path(path: Option<&str>) -> Option<&str> {
    path.map(str::trim)
        .filter(|p| p.starts_with('/') && !p.starts_with("//") && !p.contains('\\'))
}

pub fn avatar_url(auth_public_url: &str, path: Option<&str>) -> Option<String> {
    clean_avatar_path(path).map(|p| format!("{}{p}", auth_public_url.trim_end_matches('/')))
}

/// Remplace le chemin lu par `REF_COLS` par l'URL absolue.
pub fn resolve_avatars(mut refs: Vec<PlayerRef>, auth_public_url: &str) -> Vec<PlayerRef> {
    for r in &mut refs {
        r.avatar_url = avatar_url(auth_public_url, r.avatar_url.as_deref());
    }
    refs
}

/// Relie un compte SSO à son joueur : par `sso_user_id` s'il est déjà connu,
/// sinon par l'adresse (joueur importé de `players.txt`), sinon création.
///
/// Renvoie `None` si l'adresse appartient déjà à un joueur relié à un AUTRE
/// compte SSO (adresse recyclée) : on ne réattribue jamais les inscriptions,
/// cadeaux et tirages d'un joueur à un nouveau compte.
pub async fn upsert_sso(
    conn: &mut SqliteConnection,
    sso_user_id: i64,
    email: &str,
    pseudo: &str,
    avatar_path: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    let email = email.trim().to_lowercase();
    // Pas de photo dans le SSO (ou retirée) : NULL, les initiales reprennent.
    let avatar_path = clean_avatar_path(avatar_path);
    let known: Option<i64> = sqlx::query_scalar("SELECT id FROM players WHERE sso_user_id = ?")
        .bind(sso_user_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(id) = known {
        sqlx::query("UPDATE players SET pseudo = ?, avatar_path = ?, has_access = 1, updated_at = ? WHERE id = ?")
            .bind(pseudo)
            .bind(avatar_path)
            .bind(now)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        // Adresse changée dans le SSO : suivie, sauf si un autre joueur la porte déjà.
        sqlx::query("UPDATE players SET email = ? WHERE id = ? AND NOT EXISTS (SELECT 1 FROM players WHERE email = ? AND id <> ?)")
            .bind(&email)
            .bind(id)
            .bind(&email)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        return Ok(Some(id));
    }
    sqlx::query_scalar(
        "INSERT INTO players (email, sso_user_id, pseudo, avatar_path, has_access, updated_at) VALUES (?, ?, ?, ?, 1, ?)
         ON CONFLICT (email) DO UPDATE SET sso_user_id = excluded.sso_user_id, pseudo = excluded.pseudo,
             avatar_path = excluded.avatar_path, has_access = 1, updated_at = excluded.updated_at
         WHERE players.sso_user_id IS NULL OR players.sso_user_id = excluded.sso_user_id
         RETURNING id",
    )
    .bind(&email)
    .bind(sso_user_id)
    .bind(pseudo)
    .bind(avatar_path)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
}

/// Instantané de l'annuaire SSO : seuls les comptes listés gardent l'accès.
pub async fn sync_access(
    pool: &SqlitePool,
    users: &[SsoUser],
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE players SET has_access = 0")
        .execute(&mut *tx)
        .await?;
    for u in users {
        if upsert_sso(
            &mut tx,
            u.user_id,
            &u.email,
            &u.pseudo,
            u.avatar_path.as_deref(),
            now,
        )
        .await?
        .is_none()
        {
            tracing::warn!(
                sso_user_id = u.user_id,
                "adresse déjà liée à un autre compte SSO : compte ignoré"
            );
        }
    }
    tx.commit().await
}

pub async fn find(pool: &SqlitePool, id: i64) -> Result<Option<Player>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM players WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn with_access(pool: &SqlitePool) -> Result<Vec<Player>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM players WHERE has_access = 1 ORDER BY lower(pseudo)"
    )))
    .fetch_all(pool)
    .await
}

/// Joueur venu de `players.txt` : créé sans compte SSO s'il est inconnu, le
/// pseudo existant n'est jamais écrasé.
pub async fn upsert_imported(
    conn: &mut SqliteConnection,
    email: &str,
    pseudo: &str,
    now: DateTime<Utc>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO players (email, pseudo, has_access, updated_at) VALUES (?, ?, 0, ?)
         ON CONFLICT (email) DO UPDATE SET email = excluded.email
         RETURNING id",
    )
    .bind(email.trim().to_lowercase())
    .bind(pseudo)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
}

/// A line of the "Participants" page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Participant {
    pub player_id: i64,
    pub pseudo: String,
    pub avatar_url: Option<String>,
    /// They confirmed that the gift they give this edition is bought.
    pub gift_bought: bool,
}

/// The "Participants" page: who plays the latest edition (registered, or part
/// of its draw), not everyone who ever played. Before the first edition
/// exists, falls back to the players with a history.
pub async fn list_participants(
    pool: &SqlitePool,
    auth_public_url: &str,
) -> Result<Vec<Participant>, sqlx::Error> {
    let latest: Option<i64> =
        sqlx::query_scalar("SELECT id FROM editions ORDER BY year DESC LIMIT 1")
            .fetch_optional(pool)
            .await?;
    let Some(edition_id) = latest else {
        return Ok(list_visible(pool, auth_public_url)
            .await?
            .into_iter()
            .map(|p| Participant {
                player_id: p.player_id,
                pseudo: p.pseudo,
                avatar_url: p.avatar_url,
                gift_bought: false,
            })
            .collect());
    };
    let mut rows: Vec<Participant> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REF_COLS},
                EXISTS (SELECT 1 FROM assignments a
                        WHERE a.edition_id = ?1 AND a.giver_id = p.id AND a.gift_bought_at IS NOT NULL) AS gift_bought
         FROM players p
         WHERE EXISTS (SELECT 1 FROM registrations r
                       WHERE r.edition_id = ?1 AND r.player_id = p.id AND r.participating = 1)
            OR EXISTS (SELECT 1 FROM assignments a
                       WHERE a.edition_id = ?1 AND p.id IN (a.giver_id, a.receiver_id))
         ORDER BY lower(p.pseudo)",
    )))
    .bind(edition_id)
    .fetch_all(pool)
    .await?;
    for r in &mut rows {
        r.avatar_url = avatar_url(auth_public_url, r.avatar_url.as_deref());
    }
    Ok(rows)
}

/// Everyone with a history: registered to an edition, part of a draw, or
/// holding a gift.
pub async fn list_visible(
    pool: &SqlitePool,
    auth_public_url: &str,
) -> Result<Vec<PlayerRef>, sqlx::Error> {
    let refs = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {REF_COLS} FROM players p
         WHERE EXISTS (SELECT 1 FROM registrations r WHERE r.player_id = p.id AND r.participating = 1)
            OR EXISTS (SELECT 1 FROM assignments a WHERE a.giver_id = p.id OR a.receiver_id = p.id)
            OR EXISTS (SELECT 1 FROM gifts g WHERE g.player_id = p.id)
         ORDER BY lower(p.pseudo)",
    )))
    .fetch_all(pool)
    .await?;
    Ok(resolve_avatars(refs, auth_public_url))
}

/// Une fiche de l'écran admin « doublons » : de quoi reconnaître une ancienne
/// adresse (non reliée au SSO) et les années où elle a joué.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AdminPlayerRow {
    pub id: i64,
    pub pseudo: String,
    pub email: String,
    pub avatar_path: Option<String>,
    pub linked: bool,
    /// Années séparées par des virgules, croissantes.
    pub years: Option<String>,
}

pub async fn list_all(pool: &SqlitePool) -> Result<Vec<AdminPlayerRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id, p.pseudo, p.email, p.avatar_path, p.sso_user_id IS NOT NULL AS linked,
                (SELECT group_concat(year, ',') FROM (
                    SELECT DISTINCT e.year FROM editions e
                    WHERE EXISTS (SELECT 1 FROM registrations r WHERE r.edition_id = e.id AND r.player_id = p.id)
                       OR EXISTS (SELECT 1 FROM assignments a WHERE a.edition_id = e.id AND (a.giver_id = p.id OR a.receiver_id = p.id))
                    ORDER BY e.year)) AS years
         FROM players p ORDER BY lower(p.pseudo), p.id",
    )
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged {
        registrations: u64,
        assignments: u64,
        gifts: u64,
    },
    NotFound,
    SamePlayer,
    /// L'ancienne fiche est reliée à un compte SSO : la supprimer ferait
    /// recréer un joueur vide à la prochaine connexion de ce compte.
    SourceLinked,
    /// Les deux fiches figurent dans ces éditions : on ne peut pas garder deux
    /// inscriptions ni deux places de tirage pour une même personne.
    Overlap(Vec<i64>),
}

/// Fusionne l'ancienne fiche `from` (adresse abandonnée, typiquement venue
/// d'un import) dans `into` : inscriptions, tirages et cadeaux passent à
/// `into`, puis `from` est supprimée. Tout ou rien.
pub async fn merge(pool: &SqlitePool, from: i64, into: i64) -> Result<MergeOutcome, sqlx::Error> {
    if from == into {
        return Ok(MergeOutcome::SamePlayer);
    }
    // Verrou d'écriture dès l'ouverture : pas de tirage ni d'inscription qui
    // se glisse entre la vérification et le déplacement.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;

    let linked: Vec<(i64, bool)> =
        sqlx::query_as("SELECT id, sso_user_id IS NOT NULL FROM players WHERE id IN (?, ?)")
            .bind(from)
            .bind(into)
            .fetch_all(&mut *tx)
            .await?;
    if linked.len() != 2 {
        return Ok(MergeOutcome::NotFound);
    }
    if linked.iter().any(|&(id, l)| id == from && l) {
        return Ok(MergeOutcome::SourceLinked);
    }

    let overlap: Vec<i64> = sqlx::query_scalar(
        "SELECT e.year FROM editions e
         WHERE (EXISTS (SELECT 1 FROM registrations r WHERE r.edition_id = e.id AND r.player_id = ?1)
                OR EXISTS (SELECT 1 FROM assignments a WHERE a.edition_id = e.id AND ?1 IN (a.giver_id, a.receiver_id)))
           AND (EXISTS (SELECT 1 FROM registrations r WHERE r.edition_id = e.id AND r.player_id = ?2)
                OR EXISTS (SELECT 1 FROM assignments a WHERE a.edition_id = e.id AND ?2 IN (a.giver_id, a.receiver_id)))
         ORDER BY e.year",
    )
    .bind(from)
    .bind(into)
    .fetch_all(&mut *tx)
    .await?;
    if !overlap.is_empty() {
        return Ok(MergeOutcome::Overlap(overlap));
    }

    let moved = |sql: &'static str| sqlx::query(sql).bind(into).bind(from);
    let registrations = moved("UPDATE registrations SET player_id = ? WHERE player_id = ?")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let givers = moved("UPDATE assignments SET giver_id = ? WHERE giver_id = ?")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let receivers = moved("UPDATE assignments SET receiver_id = ? WHERE receiver_id = ?")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let gifts = moved("UPDATE gifts SET player_id = ? WHERE player_id = ?")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM players WHERE id = ?")
        .bind(from)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(MergeOutcome::Merged {
        registrations,
        assignments: givers + receivers,
        gifts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_absolue_seulement_pour_un_chemin_relatif() {
        let base = "https://auth.test/";
        assert_eq!(
            avatar_url(base, Some("/avatars/3.jpg")).as_deref(),
            Some("https://auth.test/avatars/3.jpg")
        );
        assert_eq!(avatar_url(base, None), None);
        assert_eq!(avatar_url(base, Some("")), None);
        assert_eq!(avatar_url(base, Some("//evil.test/x.jpg")), None);
        assert_eq!(avatar_url(base, Some("https://evil.test/x.jpg")), None);
        assert_eq!(avatar_url(base, Some("avatars/3.jpg")), None);
    }
}
