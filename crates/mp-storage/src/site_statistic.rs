use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::Row as _;
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::clock::utc_now_text;
use crate::error::StorageError;
use crate::site::normalize_domain;

/// 站点统计 `note` 中保留的最近耗时样本数量上限。
pub const MAX_STAT_SAMPLES: usize = 20;

const STAT_COLUMNS: &str = "id, domain, success, fail, seconds, lst_state, lst_mod_date, note";

// 第一条语句就是写操作：先取得 SQLite 写锁再读取并计算 note，避免并发
// record_outcome 互相覆盖样本；冲突时累加计数并刷新最后状态/时间。
const UPSERT_STAT_COUNTER: &str = "INSERT INTO sitestatistic \
    (domain, success, fail, seconds, lst_state, lst_mod_date, note) \
    VALUES (?, ?, ?, 0, ?, ?, NULL) \
    ON CONFLICT(domain) DO UPDATE SET \
    success = sitestatistic.success + excluded.success, \
    fail = sitestatistic.fail + excluded.fail, \
    lst_state = excluded.lst_state, \
    lst_mod_date = excluded.lst_mod_date";

/// 站点请求成功率与耗时统计记录。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SiteStatisticRecord {
    /// 数据库自增主键（不参与序列化）。
    #[serde(skip_serializing)]
    pub id: i64,
    /// 归一化域名键。
    pub domain: String,
    /// 成功次数。
    pub success: i64,
    /// 失败次数。
    pub fail: i64,
    /// 最近样本的平均耗时（秒，四舍五入，存在正耗时样本时至少为 1）。
    pub seconds: i64,
    /// 最后一次访问状态：0 成功，1 失败。
    pub lst_state: i64,
    /// 最后访问时间（UTC 文本 `YYYY-MM-DD HH:MM:SS`）。
    pub lst_mod_date: Option<String>,
    /// 最近至多 [`MAX_STAT_SAMPLES`] 个耗时样本：样本键 -> `elapsed_ms`。
    pub note: Option<Value>,
}

/// 站点统计仓储，对应 `sitestatistic` 表（`domain` 唯一）。
#[derive(Debug, Clone)]
pub struct SiteStatisticRepo {
    pool: SqlitePool,
}

impl SiteStatisticRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 原子记录一次站点请求结果并返回最新统计。
    ///
    /// 同一事务内累加 `success` / `fail`、写入 `lst_state`（0 成功 / 1 失败）
    /// 与 UTC `lst_mod_date`，把 `elapsed_ms` 作为新样本写入 `note` 对象（仅保留
    /// 按样本键排序最新的 [`MAX_STAT_SAMPLES`] 条），并把 `seconds` 更新为这些
    /// 样本的平均秒数（四舍五入，存在正耗时样本时至少 1）。域名先经
    /// [`normalize_domain`] 归一化；空域名返回 [`StorageError::InvalidData`]。
    pub async fn record_outcome(
        &self,
        domain: &str,
        succeeded: bool,
        elapsed_ms: u64,
    ) -> Result<SiteStatisticRecord, StorageError> {
        let normalized = normalize_domain(domain);
        if normalized.is_empty() {
            return Err(StorageError::InvalidData(
                "site statistic domain must not be empty".to_owned(),
            ));
        }
        let lst_mod_date = utc_now_text();
        let mut transaction = self.pool.begin().await?;
        sqlx::query(UPSERT_STAT_COUNTER)
            .bind(&normalized)
            .bind(i64::from(succeeded))
            .bind(i64::from(!succeeded))
            .bind(if succeeded { 0_i64 } else { 1_i64 })
            .bind(&lst_mod_date)
            .execute(&mut *transaction)
            .await?;

        let select_sql = format!("SELECT {STAT_COLUMNS} FROM sitestatistic WHERE domain = ?");
        let row = sqlx::query(&select_sql)
            .bind(&normalized)
            .fetch_one(&mut *transaction)
            .await?;
        let current = statistic_from_row(&row)?;
        let total = current.success.saturating_add(current.fail);
        let sample_key = format!("{lst_mod_date}#{total:012}");
        let mut note = match current.note {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let elapsed = i64::try_from(elapsed_ms).unwrap_or(i64::MAX);
        note.insert(sample_key, Value::from(elapsed));
        trim_samples(&mut note);
        let seconds = average_seconds(&note);
        let note_json = serde_json::to_string(&Value::Object(note)).map_err(|error| {
            StorageError::InvalidData(format!("invalid statistic note JSON: {error}"))
        })?;
        sqlx::query("UPDATE sitestatistic SET seconds = ?, note = ? WHERE domain = ?")
            .bind(seconds)
            .bind(note_json)
            .bind(&normalized)
            .execute(&mut *transaction)
            .await?;

        let row = sqlx::query(&select_sql)
            .bind(&normalized)
            .fetch_one(&mut *transaction)
            .await?;
        let record = statistic_from_row(&row)?;
        transaction.commit().await?;
        Ok(record)
    }

    /// 按域名查询统计；入参会先归一化为小写域名键。
    pub async fn get_by_domain(
        &self,
        domain: &str,
    ) -> Result<Option<SiteStatisticRecord>, StorageError> {
        let normalized = normalize_domain(domain);
        let sql = format!("SELECT {STAT_COLUMNS} FROM sitestatistic WHERE domain = ?");
        let row = sqlx::query(&sql)
            .bind(&normalized)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(statistic_from_row).transpose()
    }

    /// 返回全部统计记录，按 `id` 升序。
    pub async fn list_all(&self) -> Result<Vec<SiteStatisticRecord>, StorageError> {
        let sql = format!("SELECT {STAT_COLUMNS} FROM sitestatistic ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(statistic_from_row).collect()
    }
}

fn statistic_from_row(row: &SqliteRow) -> Result<SiteStatisticRecord, StorageError> {
    let note_raw: Option<String> = row.try_get("note")?;
    let note = note_raw
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| {
                StorageError::InvalidData(format!("invalid statistic note JSON: {error}"))
            })
        })
        .transpose()?;
    Ok(SiteStatisticRecord {
        id: row.try_get("id")?,
        domain: row.try_get("domain")?,
        success: row.try_get("success")?,
        fail: row.try_get("fail")?,
        seconds: row.try_get("seconds")?,
        lst_state: row.try_get("lst_state")?,
        lst_mod_date: row.try_get("lst_mod_date")?,
        note,
    })
}

/// 仅保留按样本键排序最新的 [`MAX_STAT_SAMPLES`] 条样本。
fn trim_samples(note: &mut Map<String, Value>) {
    if note.len() <= MAX_STAT_SAMPLES {
        return;
    }
    let mut keys: Vec<String> = note.keys().cloned().collect();
    keys.sort();
    let remove_count = note.len() - MAX_STAT_SAMPLES;
    for key in keys.into_iter().take(remove_count) {
        note.remove(&key);
    }
}

/// 对 `note` 中整数毫秒样本求平均秒数（四舍五入）。
///
/// 只要存在正的耗时样本，结果至少为 1 秒；全部样本为 0 或没有样本时为 0。
fn average_seconds(note: &Map<String, Value>) -> i64 {
    let mut count: i128 = 0;
    let mut sum: i128 = 0;
    for value in note.values() {
        if let Some(elapsed) = value.as_i64() {
            sum = sum.saturating_add(i128::from(elapsed.max(0)));
            count += 1;
        } else if let Some(elapsed) = value.as_u64() {
            sum = sum.saturating_add(i128::from(elapsed));
            count += 1;
        }
    }
    if count == 0 || sum <= 0 {
        return 0;
    }
    let rounded = (sum + count * 500) / (count * 1_000);
    let seconds = rounded.max(1);
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{MAX_STAT_SAMPLES, SiteStatisticRepo};
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::test_support::{temp_dir, test_database};

    fn assert_timestamp_format(text: &str) {
        let bytes = text.as_bytes();
        assert_eq!(bytes.len(), 19, "timestamp must be 19 chars: {text}");
        for (index, byte) in bytes.iter().enumerate() {
            match index {
                4 | 7 => assert_eq!(*byte, b'-'),
                10 => assert_eq!(*byte, b' '),
                13 | 16 => assert_eq!(*byte, b':'),
                _ => assert!(
                    byte.is_ascii_digit(),
                    "unexpected byte at index {index}: {text}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn record_outcome_accumulates_counts_and_rounds_average() {
        let (database, _dir) = test_database("stat-outcomes").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        assert!(repo.list_all().await.expect("list works").is_empty());
        assert!(
            repo.get_by_domain("example.com")
                .await
                .expect("lookup works")
                .is_none()
        );

        let first = repo
            .record_outcome("HTTPS://Example.COM:443/torrents", true, 1_500)
            .await
            .expect("outcome recorded");
        assert_eq!(first.domain, "example.com");
        assert_eq!(first.success, 1);
        assert_eq!(first.fail, 0);
        assert_eq!(first.lst_state, 0);
        assert_eq!(first.seconds, 2);
        assert_timestamp_format(
            first
                .lst_mod_date
                .as_deref()
                .expect("timestamp is populated"),
        );
        let note = first
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note is an object");
        assert_eq!(note.len(), 1);
        assert_eq!(note.values().next().and_then(Value::as_i64), Some(1_500));

        let second = repo
            .record_outcome("example.com", false, 500)
            .await
            .expect("outcome recorded");
        assert_eq!(second.success, 1);
        assert_eq!(second.fail, 1);
        assert_eq!(second.lst_state, 1);
        assert_eq!(second.seconds, 1);
        assert_eq!(
            second
                .note
                .as_ref()
                .and_then(Value::as_object)
                .expect("note is an object")
                .len(),
            2
        );

        let third = repo
            .record_outcome("example.com", true, 100)
            .await
            .expect("outcome recorded");
        assert_eq!(third.success, 2);
        assert_eq!(third.fail, 1);
        assert_eq!(third.lst_state, 0);
        assert_eq!(third.seconds, 1, "700ms average rounds up to 1 second");

        let fetched = repo
            .get_by_domain("EXAMPLE.com.")
            .await
            .expect("lookup works")
            .expect("stat exists");
        assert_eq!(fetched, third);
        assert_eq!(repo.list_all().await.expect("list works"), vec![third]);

        let encoded = serde_json::to_value(&first).expect("stat serializes");
        assert!(encoded.get("id").is_none());
        assert_eq!(encoded["domain"], "example.com");
        assert_eq!(encoded["success"], 1);
        assert_eq!(encoded["lst_state"], 0);
        database.close().await;
    }

    #[tokio::test]
    async fn seconds_rounds_average_and_is_at_least_one_for_positive_elapsed() {
        let (database, _dir) = test_database("stat-seconds").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());

        let one_ms = repo
            .record_outcome("fast.example.com", true, 1)
            .await
            .expect("outcome recorded");
        assert_eq!(one_ms.seconds, 1);

        let zero = repo
            .record_outcome("zero.example.com", true, 0)
            .await
            .expect("outcome recorded");
        assert_eq!(zero.seconds, 0);

        let rounded_up = repo
            .record_outcome("round.example.com", true, 2_500)
            .await
            .expect("outcome recorded");
        assert_eq!(rounded_up.seconds, 3);

        let first = repo
            .record_outcome("avg.example.com", true, 14_400)
            .await
            .expect("outcome recorded");
        assert_eq!(first.seconds, 14);
        let second = repo
            .record_outcome("avg.example.com", true, 15_000)
            .await
            .expect("outcome recorded");
        assert_eq!(second.seconds, 15, "14.7s average rounds to 15s");

        let low = repo
            .record_outcome("low.example.com", true, 400)
            .await
            .expect("outcome recorded");
        assert_eq!(
            low.seconds, 1,
            "positive elapsed never reports zero seconds"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn note_ring_keeps_only_latest_twenty_samples() {
        let (database, _dir) = test_database("stat-ring").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        let mut last = None;
        for index in 0..100_u64 {
            last = Some(
                repo.record_outcome("ring.example.com", index % 2 == 0, (index + 1) * 100)
                    .await
                    .expect("outcome recorded"),
            );
            if index == 19 || index == 20 {
                let note = last
                    .as_ref()
                    .and_then(|record| record.note.as_ref())
                    .and_then(Value::as_object)
                    .expect("note is an object");
                assert_eq!(
                    note.len(),
                    MAX_STAT_SAMPLES,
                    "note stays at the sample cap after outcome {index}"
                );
            }
        }
        let last = last.expect("at least one outcome was recorded");
        assert_eq!(last.success, 50);
        assert_eq!(last.fail, 50);
        let note = last
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note is an object");
        assert_eq!(note.len(), MAX_STAT_SAMPLES);
        let mut samples: Vec<i64> = note.values().filter_map(Value::as_i64).collect();
        samples.sort_unstable();
        let expected: Vec<i64> = (81..=100).map(|index| index * 100).collect();
        assert_eq!(
            samples, expected,
            "only the latest 20 elapsed_ms samples remain"
        );
        assert_eq!(last.seconds, 9, "average of the last 20 samples is 9.05s");

        let stored = repo
            .get_by_domain("ring.example.com")
            .await
            .expect("lookup works")
            .expect("stat exists");
        let stored_note = stored
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note is an object");
        assert_eq!(stored_note.len(), MAX_STAT_SAMPLES);
        assert_eq!(stored.seconds, 9);
        assert_eq!(repo.list_all().await.expect("list works").len(), 1);
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_outcomes_are_all_counted_and_note_stays_bounded() {
        let dir = temp_dir("stat-concurrent");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let repo = SiteStatisticRepo::new(database.pool().clone());
        let mut handles = Vec::new();
        for index in 0..20_u64 {
            let repo = repo.clone();
            handles.push(tokio::spawn(async move {
                repo.record_outcome("concurrent.example.com", index % 2 == 0, 1_000 + index)
                    .await
            }));
        }
        for handle in handles {
            handle.await.expect("task joins").expect("outcome recorded");
        }
        let record = repo
            .get_by_domain("concurrent.example.com")
            .await
            .expect("lookup works")
            .expect("stat exists");
        assert_eq!(record.success, 10);
        assert_eq!(record.fail, 10);
        let note = record
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note is an object");
        assert_eq!(note.len(), MAX_STAT_SAMPLES);
        database.close().await;
    }

    #[tokio::test]
    async fn record_outcome_rejects_empty_domain() {
        let (database, _dir) = test_database("stat-empty-domain").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        let result = repo.record_outcome("  https://  ", true, 100).await;
        assert!(matches!(result, Err(StorageError::InvalidData(_))));
        assert!(repo.list_all().await.expect("list works").is_empty());
        database.close().await;
    }
}
