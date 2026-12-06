//! Daily full rebuild of `kanban_ticket_cache` — the drift safety net
//! described in `cache`'s module doc, for edits the incremental write/delete
//! hooks can't see (git pull, Syncthing, a bug). This is the first
//! scheduled/cron-style background job in this codebase; kept deliberately
//! simple (sleep-until-next-run loop) rather than pulling in a cron crate
//! for one job.

use std::time::Duration;

use time::OffsetDateTime;

use crate::state::AppState;

/// Time of day (UTC) the daily rebuild runs at. Picked to match "3am" from
/// the original ask; UTC rather than any local timezone to avoid DST/locale
/// complexity for a single background maintenance job.
const REBUILD_HOUR_UTC: u8 = 3;

/// Spawn the daily-rebuild background task. Fire-and-forget: failures are
/// logged, never propagated (a missed rebuild just means the cache stays
/// however stale it already was until the next attempt — strictly no worse
/// than before this table existed).
pub fn spawn_daily_rebuild(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(duration_until_next_run(OffsetDateTime::now_utc())).await;
            if let Err(err) = super::cache::rebuild_full(&state).await {
                tracing::error!(error = %err, "kanban cache daily rebuild failed");
            } else {
                tracing::info!("kanban cache daily rebuild completed");
            }
        }
    });
}

/// How long to sleep from `now` until the next `REBUILD_HOUR_UTC:00` UTC —
/// today's if it hasn't passed yet, otherwise tomorrow's.
fn duration_until_next_run(now: OffsetDateTime) -> Duration {
    let today_target = now
        .replace_hour(REBUILD_HOUR_UTC)
        .and_then(|t| t.replace_minute(0))
        .and_then(|t| t.replace_second(0))
        .and_then(|t| t.replace_nanosecond(0))
        .unwrap_or(now);
    let target = if today_target > now {
        today_target
    } else {
        today_target + time::Duration::days(1)
    };
    let secs = (target - now).whole_seconds().max(1) as u64;
    Duration::from_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn sleeps_until_later_today_when_target_not_yet_passed() {
        let now = datetime!(2026 - 12 - 05 1:00:00 UTC);
        let dur = duration_until_next_run(now);
        assert_eq!(dur, Duration::from_secs(2 * 3600));
    }

    #[test]
    fn sleeps_until_tomorrow_when_target_already_passed() {
        let now = datetime!(2026 - 12 - 05 10:00:00 UTC);
        let dur = duration_until_next_run(now);
        // 14h to midnight + 3h into tomorrow = 17h.
        assert_eq!(dur, Duration::from_secs(17 * 3600));
    }

    #[test]
    fn sleeps_a_full_day_when_exactly_at_the_target() {
        let now = datetime!(2026 - 12 - 05 3:00:00 UTC);
        let dur = duration_until_next_run(now);
        assert_eq!(dur, Duration::from_secs(24 * 3600));
    }
}
