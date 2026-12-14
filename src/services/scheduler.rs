//! Boucle de fond : chaque minute, tirer les éditions dont la deadline est
//! passée et relancer les retardataires. L'état vit en base : un conteneur
//! arrêté à la deadline tire au premier tour après son redémarrage.

use crate::{
    error::ApiResult,
    repo::editions,
    services::{
        draw_service::{self, DrawOutcome},
        mailing,
    },
    state::AppState,
};
use std::time::Duration;
use tokio::{task::JoinHandle, time::MissedTickBehavior};

pub fn reminder_before() -> chrono::Duration {
    chrono::Duration::hours(48)
}

/// The "is your gift bought?" mail goes out this long before the reveal.
pub fn gift_reminder_before() -> chrono::Duration {
    chrono::Duration::days(15)
}

/// Past this delay the mail no longer goes out: "15 days left" would be false
/// (reveal date set late, or a draw made less than 15 days before it).
pub fn gift_reminder_grace() -> chrono::Duration {
    chrono::Duration::hours(24)
}

pub async fn tick(state: &AppState) -> ApiResult<()> {
    // Expired sign-in sessions nobody came back for.
    if let Some(sessions) = &state.sessions {
        sessions.sweep().await?;
    }
    let now = state.now();
    for e in editions::open_editions(&state.pool).await? {
        if e.deadline <= now {
            match draw_service::run_draw(state, e.id).await? {
                DrawOutcome::Drawn => tracing::info!(year = e.year, "tirage automatique effectué"),
                DrawOutcome::AlreadyDone => {}
                DrawOutcome::Failed(reason) => {
                    tracing::warn!(year = e.year, %reason, "tirage automatique impossible")
                }
            }
            continue;
        }
        let remind_at = e.deadline - reminder_before();
        let created_early_enough = e.created_at <= remind_at;
        if e.reminder_sent_at.is_none()
            && created_early_enough
            && now >= remind_at
            && editions::mark_reminder_sent(&state.pool, e.id, now).await?
        {
            state.spawn(mailing::remind(state.clone(), e.id));
        }
    }
    for e in editions::awaiting_gift_reminder(&state.pool).await? {
        let Some(reveal_at) = e.reveal_at else {
            continue;
        };
        let remind_at = reveal_at - gift_reminder_before();
        if now >= remind_at
            && now < remind_at + gift_reminder_grace()
            && editions::mark_gift_reminder_sent(&state.pool, e.id, now).await?
        {
            state.spawn(mailing::remind_gifts(state.clone(), e.id));
        }
    }
    Ok(())
}

pub fn spawn(state: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(e) = tick(&state).await {
                tracing::error!(error = %e, "tour du planificateur en échec");
            }
        }
    })
}
