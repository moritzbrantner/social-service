use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use jiff::Timestamp;
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    auth::RequestContext,
    error::ApiError,
    features::Feature,
    models::{LimitQuery, Post, PostAudience, PostRow, SavedPost},
    state::AppState,
    visibility::Visibility,
};

use super::posts::ensure_post_visible;

#[derive(FromRow)]
struct SavedPostRecord {
    id: Uuid,
    author_id: Uuid,
    body: String,
    visibility: Visibility,
    audience: PostAudience,
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    created_at: Timestamp,
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    updated_at: Timestamp,
    version: i64,
    #[sqlx(try_from = "jiff_sqlx::Timestamp")]
    saved_at: Timestamp,
}

pub async fn save_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(post_id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.features.require(Feature::Saves)?;
    let context = RequestContext::from_headers(&headers)?;
    ensure_post_visible(&state, context.app_id.0, post_id, Some(context.user_id.0)).await?;

    sqlx::query(
        "INSERT INTO post_saves (app_id, user_id, post_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(context.app_id.0)
    .bind(context.user_id.0)
    .bind(post_id)
    .execute(&state.pool)
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn unsave_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(post_id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.features.require(Feature::Saves)?;
    let context = RequestContext::from_headers(&headers)?;

    sqlx::query("DELETE FROM post_saves WHERE app_id = $1 AND user_id = $2 AND post_id = $3")
        .bind(context.app_id.0)
        .bind(context.user_id.0)
        .bind(post_id)
        .execute(&state.pool)
        .await?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_saved_posts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LimitQuery>,
) -> Result<Json<Vec<SavedPost>>, ApiError> {
    state.features.require(Feature::Saves)?;
    let context = RequestContext::from_headers(&headers)?;
    let rows = sqlx::query_as::<_, SavedPostRecord>(
        "SELECT p.id, p.author_id, p.body, p.visibility, p.audience, p.created_at, p.updated_at, p.version, s.created_at AS saved_at FROM post_saves s JOIN posts p ON p.app_id = s.app_id AND p.id = s.post_id WHERE s.app_id = $1 AND s.user_id = $2 AND (p.author_id = $2 OR p.audience = 'public' OR ($3 = TRUE AND p.audience = 'approved_followers' AND EXISTS (SELECT 1 FROM follow_approvals fa WHERE fa.app_id = $1 AND fa.requester_id = $2 AND fa.target_id = p.author_id))) AND ($4 = FALSE OR (NOT EXISTS (SELECT 1 FROM moderation_content_states mcs WHERE mcs.app_id = $1 AND mcs.target_type = 'post' AND mcs.target_id = p.id AND mcs.state <> 'active') AND NOT EXISTS (SELECT 1 FROM moderation_account_states mas WHERE mas.app_id = $1 AND mas.user_id = p.author_id AND mas.state IN ('suspended', 'banned')))) AND ($5 = FALSE OR NOT social_users_blocked($1, $2, p.author_id)) ORDER BY s.created_at DESC, p.id ASC LIMIT $6",
    )
    .bind(context.app_id.0)
    .bind(context.user_id.0)
    .bind(state.features.is_enabled(Feature::FollowRequests))
    .bind(state.features.is_enabled(Feature::Moderation))
    .bind(state.features.is_enabled(Feature::Blocks))
    .bind(query.limit())
    .fetch_all(&state.pool)
    .await?;

    let post_ids = rows.iter().map(|row| row.id).collect::<Vec<_>>();
    let mut media_by_post = load_saved_post_media(&state, context.app_id.0, &post_ids).await?;

    let mut saved_posts = Vec::with_capacity(rows.len());
    for row in rows {
        saved_posts.push(SavedPost {
            post: Post {
                audience: row.audience,
                media_ids: media_by_post.remove(&row.id).unwrap_or_default(),
                row: PostRow {
                    id: row.id,
                    author_id: row.author_id,
                    body: row.body,
                    visibility: row.visibility,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                    version: row.version,
                },
            },
            saved_at: row.saved_at,
        });
    }

    Ok(Json(saved_posts))
}

async fn load_saved_post_media(
    state: &AppState,
    app_id: Uuid,
    post_ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<Uuid>>, ApiError> {
    if post_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let media_rows = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT relation.post_id, relation.media_id FROM post_media relation WHERE relation.app_id = $1 AND relation.post_id = ANY($2) AND ($3 = FALSE OR NOT EXISTS (SELECT 1 FROM moderation_content_states mcs WHERE mcs.app_id = $1 AND mcs.target_type = 'media' AND mcs.target_id = relation.media_id AND mcs.state <> 'active')) ORDER BY relation.post_id ASC, relation.position ASC",
    )
    .bind(app_id)
    .bind(post_ids)
    .bind(state.features.is_enabled(Feature::Moderation))
    .fetch_all(&state.pool)
    .await?;

    let mut media_by_post = HashMap::<Uuid, Vec<Uuid>>::with_capacity(post_ids.len());
    for (post_id, media_id) in media_rows {
        media_by_post.entry(post_id).or_default().push(media_id);
    }
    Ok(media_by_post)
}
