//! Album revisions and restores.

use sqlx::PgConnection;
use uuid::Uuid;

use super::resolve::{check_album_kind, check_credits, resolve_credits};
use super::{EditRejected, Source, Written, check_base, invalid, restore_reason, same_data};
use crate::model::AlbumData;

/// Creates an album with revision 0.
pub async fn create_album(
    conn: &mut PgConnection,
    data: &AlbumData,
    source: Source,
    reason: &str,
) -> anyhow::Result<Uuid> {
    data.validate().map_err(invalid)?;
    check_album_kind(conn, &data.kind).await?;
    let album_id = sqlx::query_scalar!(
        "INSERT INTO albums (title, kind, release_date) VALUES ($1, $2, $3) RETURNING id",
        data.title,
        data.kind,
        data.release_date
    )
    .fetch_one(&mut *conn)
    .await?;
    write_album(conn, album_id, None, data, source, reason).await?;
    Ok(album_id)
}

pub async fn write_album(
    conn: &mut PgConnection,
    album_id: Uuid,
    base: Option<Uuid>,
    data: &AlbumData,
    source: Source,
    reason: &str,
) -> anyhow::Result<Written> {
    data.validate().map_err(invalid)?;
    let resolved = AlbumData {
        credits: resolve_credits(conn, &data.credits).await?,
        ..data.clone()
    };
    let data = &resolved;
    let exists = sqlx::query_scalar!("SELECT id FROM albums WHERE id = $1 FOR UPDATE", album_id)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Err(EditRejected::NotFound("album").into());
    }

    let latest = sqlx::query!(
        "SELECT id, data FROM album_revisions WHERE album_id = $1 ORDER BY id DESC LIMIT 1",
        album_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    check_base(base, latest.as_ref().map(|r| r.id))?;
    if let Some(latest) = &latest
        && same_data(&latest.data, data)
    {
        return Ok(Written {
            revision_id: latest.id,
            changed: false,
        });
    }
    check_album_kind(conn, &data.kind).await?;
    check_credits(conn, &data.credits).await?;

    sqlx::query!(
        "UPDATE albums SET title = $2, kind = $3, release_date = $4 WHERE id = $1",
        album_id,
        data.title,
        data.kind,
        data.release_date
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!("DELETE FROM album_credits WHERE album_id = $1", album_id)
        .execute(&mut *conn)
        .await?;
    for (position, credit) in data.credits.iter().enumerate() {
        sqlx::query!(
            r#"
            INSERT INTO album_credits (album_id, artist_id, role, alias_id, position)
            VALUES ($1, $2, $3, $4, $5)
            "#,
            album_id,
            credit.artist_id,
            credit.role,
            credit.alias_id,
            position as i16,
        )
        .execute(&mut *conn)
        .await?;
    }

    let revision_id = sqlx::query_scalar!(
        r#"
        INSERT INTO album_revisions (album_id, source, reason, data)
        VALUES ($1, $2, $3, $4)
        RETURNING id
        "#,
        album_id,
        source.as_str(),
        reason,
        serde_json::to_value(data)?,
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(Written {
        revision_id,
        changed: true,
    })
}

pub async fn restore_album_revision(
    conn: &mut PgConnection,
    revision_id: Uuid,
    reason: &str,
) -> anyhow::Result<Written> {
    let Some(old) = sqlx::query!(
        "SELECT album_id, data FROM album_revisions WHERE id = $1",
        revision_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Err(EditRejected::NotFound("revision").into());
    };
    let data: AlbumData = serde_json::from_value(old.data)?;
    let reason = restore_reason(reason, revision_id);
    write_album(conn, old.album_id, None, &data, Source::Restore, &reason).await
}
