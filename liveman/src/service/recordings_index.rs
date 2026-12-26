use std::collections::HashSet;

use anyhow::Result;
use chrono::{DateTime, FixedOffset, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set,
};
use uuid::Uuid;

use crate::entity::recordings::{self, Entity as Recordings};

#[derive(Clone)]
pub struct RecordingsIndexService;

impl RecordingsIndexService {
    pub async fn upsert(
        db: &DatabaseConnection,
        stream: &str,
        record: &str,
        mpd_path: &str,
    ) -> Result<recordings::Model> {
        if let Some(existing) = Recordings::find()
            .filter(recordings::Column::Stream.eq(stream))
            .filter(recordings::Column::Record.eq(record))
            .one(db)
            .await?
        {
            let mut am: recordings::ActiveModel = existing.into();
            am.mpd_path = Set(mpd_path.to_string());
            am.updated_at = Set(Utc::now().with_timezone(&FixedOffset::east_opt(0).unwrap()));
            Ok(am.update(db).await?)
        } else {
            let now_fixed = Utc::now().with_timezone(&FixedOffset::east_opt(0).unwrap());
            let am = recordings::ActiveModel {
                id: Set(Uuid::new_v4()),
                stream: Set(stream.to_string()),
                record: Set(record.to_string()),
                mpd_path: Set(mpd_path.to_string()),
                created_at: Set(now_fixed),
                updated_at: Set(now_fixed),
            };
            Ok(am.insert(db).await?)
        }
    }

    pub async fn list_by_stream(
        db: &DatabaseConnection,
        stream: &str,
    ) -> Result<Vec<recordings::Model>> {
        Ok(Recordings::find()
            .filter(recordings::Column::Stream.eq(stream))
            .all(db)
            .await?)
    }

    pub async fn pull(
        db: &DatabaseConnection,
        req: &api::recorder::PullRecordingsRequest,
    ) -> Result<api::recorder::PullRecordingsResponse> {
        let mut query = Recordings::find().order_by_asc(recordings::Column::UpdatedAt);
        if let Some(stream) = req.stream.as_deref() {
            query = query.filter(recordings::Column::Stream.eq(stream));
        }
        if let Some(since_ts) = req.since_ts
            && let Some(since_utc) = DateTime::from_timestamp_micros(since_ts)
        {
            let since_fixed = since_utc.with_timezone(&FixedOffset::east_opt(0).unwrap());
            query = query.filter(recordings::Column::UpdatedAt.gt(since_fixed));
        }
        if req.limit > 0 {
            query = query.limit(u64::from(req.limit));
        }
        let rows = query.all(db).await?;
        let last_ts = rows.last().map(|m| m.updated_at.timestamp_micros());
        let sessions = rows
            .into_iter()
            .map(|m| api::recorder::RecordingSession {
                id: Some(m.record),
                stream: m.stream,
                start_ts: m.created_at.timestamp_micros(),
                end_ts: Some(m.updated_at.timestamp_micros()),
                duration_ms: None,
                mpd_path: m.mpd_path,
                status: api::recorder::RecordingStatus::Acked,
            })
            .collect();
        Ok(api::recorder::PullRecordingsResponse { sessions, last_ts })
    }

    pub async fn matching_keys(
        db: &DatabaseConnection,
        keys: &[api::recorder::RecordingKey],
    ) -> Result<HashSet<(String, String)>> {
        if keys.is_empty() {
            return Ok(HashSet::new());
        }
        let wanted: HashSet<(&str, &str)> = keys
            .iter()
            .map(|k| (k.stream.as_str(), k.record.as_str()))
            .collect();
        let streams: Vec<String> = keys
            .iter()
            .map(|k| k.stream.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let rows = Recordings::find()
            .filter(recordings::Column::Stream.is_in(streams))
            .all(db)
            .await?;
        Ok(rows
            .into_iter()
            .filter(|m| wanted.contains(&(m.stream.as_str(), m.record.as_str())))
            .map(|m| (m.stream, m.record))
            .collect())
    }

    pub async fn delete_keys(
        db: &DatabaseConnection,
        keys: &[api::recorder::RecordingKey],
    ) -> Result<Vec<recordings::Model>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: HashSet<(&str, &str)> = keys
            .iter()
            .map(|k| (k.stream.as_str(), k.record.as_str()))
            .collect();
        let streams: Vec<String> = keys
            .iter()
            .map(|k| k.stream.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let rows: Vec<recordings::Model> = Recordings::find()
            .filter(recordings::Column::Stream.is_in(streams))
            .all(db)
            .await?
            .into_iter()
            .filter(|m| wanted.contains(&(m.stream.as_str(), m.record.as_str())))
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = rows.iter().map(|m| m.id).collect();
        Recordings::delete_many()
            .filter(recordings::Column::Id.is_in(ids))
            .exec(db)
            .await?;
        Ok(rows)
    }
}
