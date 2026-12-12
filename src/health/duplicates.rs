//! Full-library audio duplicate sweep and open-flag annotation for Settings → Health.

use acetate_audioprint::Print;
use uuid::Uuid;

use crate::db;

use super::{Context, Finding};

pub(super) async fn check(ctx: &Context) -> anyhow::Result<Vec<Finding>> {
    let mut findings = Vec::new();

    // 1. Report print coverage so the admin knows if background printing is still catching up.
    let stats = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let s = db::prints::stats(&mut tx).await?;
        system.end(&mut tx).await?;
        s
    };
    if stats.printed < stats.total {
        findings.push(Finding::note(format!(
            "{} of {} audio files have prints so far (the rest are printed in the background).",
            stats.printed, stats.total
        )));
    }

    // 2. Annotate existing open `possible_duplicate` flags that don't yet have `related.audio`.
    let open_flags: Vec<(Uuid, String, serde_json::Value)> = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let rows = sqlx::query_as(
            r#"
            SELECT rf.id, f.sha256, rf.related
            FROM review_flags rf
            JOIN tracks t ON t.id = rf.track_id
            JOIN files f ON f.id = t.file_id
            WHERE rf.kind = 'possible_duplicate'
              AND rf.resolved_at IS NULL
              AND t.merged_into IS NULL
              AND f.purged_at IS NULL
            ORDER BY rf.id
            "#,
        )
        .fetch_all(&mut *tx)
        .await?;
        system.end(&mut tx).await?;
        rows
    };

    ctx.progress.step("annotating open duplicate flags", open_flags.len() as u64);
    let mut annotated = 0usize;
    for (idx, (flag_id, sha256, related)) in open_flags.into_iter().enumerate() {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        if db::review::annotate_open_duplicate_flag(&mut tx, &ctx.store, flag_id, &sha256, &related).await? {
            system.end(&mut tx).await?;
            tx.commit().await?;
            annotated += 1;
        }
        ctx.progress.set_done((idx + 1) as u64);
    }
    if annotated > 0 {
        findings.push(Finding::note(format!("Added audio verdicts to {annotated} open duplicate flag(s).")));
    }

    // 3. Sweep all printed active tracks for newly discovered audio duplicates.
    let tracks = {
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        let list = db::prints::printed_active_tracks(&mut tx).await?;
        system.end(&mut tx).await?;
        list
    };

    ctx.progress.step("checking audio duplicates", tracks.len() as u64);
    let mut flagged = 0usize;
    for (idx, (track_id, sha256)) in tracks.into_iter().enumerate() {
        let Some(bytes) = ctx.store.read_print(&sha256).await? else {
            ctx.progress.set_done((idx + 1) as u64);
            continue;
        };
        let Ok(print) = Print::from_bytes(&bytes) else {
            ctx.progress.set_done((idx + 1) as u64);
            continue;
        };
        let mut tx = db::begin(&ctx.pool, None).await?;
        let system = db::as_system(&mut tx).await?;
        if let Some(coarse) = db::prints::stored_coarse_hashes(&mut tx, &sha256).await?
            && db::review::flag_audio_duplicates(&mut tx, &ctx.store, track_id, &sha256, &print, &coarse, &[]).await?
        {
            system.end(&mut tx).await?;
            tx.commit().await?;
            flagged += 1;
            findings.push(Finding::note(format!("Flagged track {track_id} as a possible audio duplicate.")));
        }
        ctx.progress.set_done((idx + 1) as u64);
    }

    if flagged > 0 {
        findings.push(Finding::note(format!("Raised {flagged} new possible duplicate flag(s) (see Review).")));
    }
    Ok(findings)
}
