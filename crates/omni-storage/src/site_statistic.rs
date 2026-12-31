use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::site::normalize_domain;

/// 站点统计 `note` 中保留的最近耗时样本数量上限。
pub const MAX_STAT_SAMPLES: usize = 20;

const STAT_COLUMNS: &str = "id, domain, success, fail, seconds, last_state, updated_at, note";

// 第一条语句就是写操作：先取得 SQLite 写锁再读取并计算 note，避免并发
// record_outcome 互相覆盖样本；冲突时累加计数并刷新最后状态/时间。
const UPSERT_STAT_COUNTER: &str = "INSERT INTO site_statistics \
    (domain, success, fail, seconds, last_state, updated_at, note) \
    VALUES (?, ?, ?, 0, ?, ?, NULL) \
    ON CONFLICT(domain) DO UPDATE SET \
    success = site_statistics.success + excluded.success, \
    fail = site_statistics.fail + excluded.fail, \
    last_state = excluded.last_state, \
    updated_at = excluded.updated_at";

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
    pub last_state: i64,
    /// 最后访问时间（Unix 秒）。
    pub updated_at: i64,
    /// 最近至多 [`MAX_STAT_SAMPLES`] 个耗时样本：样本键 -> `elapsed_ms`。
    pub note: Option<Value>,
}

/// 站点统计仓储，对应 `site_statistics` 表（`domain` 唯一，外键级联站点删除）。
#[derive(Debug, Clone)]
pub struct SiteStatisticRepo {
    pools: DbPools,
}

impl SiteStatisticRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 原子记录一次站点请求结果并返回最新统计。
    ///
    /// 域名必须已对应一个现存站点，否则外键约束会拒绝写入，避免孤儿统计。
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
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(UPSERT_STAT_COUNTER)
            .bind(&normalized)
            .bind(i64::from(succeeded))
            .bind(i64::from(!succeeded))
            .bind(if succeeded { 0_i64 } else { 1_i64 })
            .bind(now)
            .execute(&mut *transaction)
            .await?;

        let select_sql = format!("SELECT {STAT_COLUMNS} FROM site_statistics WHERE domain = ?");
        let row = sqlx::query(&select_sql)
            .bind(&normalized)
            .fetch_one(&mut *transaction)
            .await?;
        let current = statistic_from_row(&row)?;
        let total = current.success.saturating_add(current.fail);
        let sample_key = format!("{:010}#{total:012}", current.updated_at);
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
        sqlx::query("UPDATE site_statistics SET seconds = ?, note = ? WHERE domain = ?")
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
        let sql = format!("SELECT {STAT_COLUMNS} FROM site_statistics WHERE domain = ?");
        let row = sqlx::query(&sql)
            .bind(&normalized)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(statistic_from_row).transpose()
    }

    /// 返回全部统计记录，按 `id` 升序。
    pub async fn list_all(&self) -> Result<Vec<SiteStatisticRecord>, StorageError> {
        let sql = format!("SELECT {STAT_COLUMNS} FROM site_statistics ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(statistic_from_row).collect()
    }

    /// 1-based 分页返回统计记录与总数。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<SiteStatisticRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM site_statistics")
            .fetch_one(self.pools.read())
            .await?;
        let sql =
            format!("SELECT {STAT_COLUMNS} FROM site_statistics ORDER BY id LIMIT ? OFFSET ?");
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let records = rows
            .iter()
            .map(statistic_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((records, u64::try_from(total).unwrap_or(0)))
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
        last_state: row.try_get("last_state")?,
        updated_at: row.try_get("updated_at")?,
        note,
    })
}

fn trim_samples(note: &mut Map<String, Value>) {
    if note.len() <= MAX_STAT_SAMPLES {
        return;
    }
    let mut keys: Vec<String> = note.keys().cloned().collect();
    keys.sort_by(|left, right| {
        let left_time = left
            .split_once('#')
            .and_then(|(timestamp, _)| timestamp.parse::<i64>().ok());
        let right_time = right
            .split_once('#')
            .and_then(|(timestamp, _)| timestamp.parse::<i64>().ok());
        left_time.cmp(&right_time).then_with(|| left.cmp(right))
    });
    let remove_count = note.len() - MAX_STAT_SAMPLES;
    for key in keys.into_iter().take(remove_count) {
        note.remove(&key);
    }
}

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
    use serde_json::{Map, Value, json};

    use super::{MAX_STAT_SAMPLES, SiteStatisticRepo, trim_samples};
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::site::{NewSite, SiteRepo};
    use crate::test_support::{temp_dir, test_database};
    use crate::vault::CredentialVault;

    fn new_site(domain: &str) -> NewSite {
        NewSite {
            name: "test".to_owned(),
            domain: domain.to_owned(),
            url: format!("https://{domain}"),
            priority: 1,
            rss: None,
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 15,
            is_active: true,
        }
    }

    async fn seed_site(database: &Database, domain: &str) {
        let repo = SiteRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        repo.create(&new_site(domain)).await.expect("site created");
    }

    #[tokio::test]
    async fn record_outcome_accumulates_counts_and_rounds_average() {
        let (database, _dir) = test_database("stat-outcomes").await;
        seed_site(&database, "example.com").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        assert!(repo.list_all().await.expect("list works").is_empty());
        let first = repo
            .record_outcome("HTTPS://Example.COM:443/torrents", true, 1_500)
            .await
            .expect("outcome recorded");
        assert_eq!(first.domain, "example.com");
        assert_eq!(first.success, 1);
        assert_eq!(first.fail, 0);
        assert_eq!(first.last_state, 0);
        assert_eq!(first.seconds, 2);
        assert!(first.updated_at > 1_600_000_000, "Unix seconds timestamp");
        let note = first
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note");
        assert_eq!(note.len(), 1);
        database.close().await;
    }

    #[tokio::test]
    async fn note_stays_bounded_and_orphan_domains_are_rejected() {
        let (database, _dir) = test_database("stat-bounded").await;
        seed_site(&database, "ring.example.com").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        let mut last = None;
        for index in 0..100_u64 {
            last = Some(
                repo.record_outcome("ring.example.com", index % 2 == 0, (index + 1) * 100)
                    .await
                    .expect("outcome recorded"),
            );
        }
        let last = last.expect("outcome");
        assert_eq!(last.success, 50);
        assert_eq!(last.fail, 50);
        let note = last.note.as_ref().and_then(Value::as_object).expect("note");
        assert_eq!(note.len(), MAX_STAT_SAMPLES);
        let mut samples: Vec<i64> = note.values().filter_map(Value::as_i64).collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            (81..=100).map(|index| index * 100).collect::<Vec<_>>()
        );
        assert_eq!(last.seconds, 9);
        assert!(matches!(
            repo.record_outcome("missing.example.com", true, 100).await,
            Err(StorageError::Database(_))
        ));
        database.close().await;
    }

    #[tokio::test]
    async fn deleting_site_cascades_statistics() {
        let (database, _dir) = test_database("stat-cascade").await;
        seed_site(&database, "cascade.example.com").await;
        let site_repo = SiteRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let site = site_repo
            .get_by_domain("cascade.example.com")
            .await
            .expect("lookup")
            .expect("site");
        let stat_repo = SiteStatisticRepo::new(database.pool().clone());
        stat_repo
            .record_outcome("cascade.example.com", true, 100)
            .await
            .expect("stat recorded");
        assert!(site_repo.delete(site.id).await.expect("delete"));
        assert!(
            stat_repo
                .get_by_domain("cascade.example.com")
                .await
                .expect("lookup")
                .is_none()
        );
        database.close().await;
    }

    #[tokio::test]
    async fn pagination_is_1_based_and_total_is_exact() {
        let (database, _dir) = test_database("stat-page").await;
        for index in 0..3 {
            seed_site(&database, &format!("s{index}.example.com")).await;
        }
        let repo = SiteStatisticRepo::new(database.pool().clone());
        for index in 0..3 {
            repo.record_outcome(&format!("s{index}.example.com"), true, 100)
                .await
                .expect("record");
        }
        let (items, total) = repo.list_page(2, 2).await.expect("page");
        assert_eq!(total, 3);
        assert_eq!(items.len(), 1);
        database.close().await;
    }

    #[tokio::test]
    async fn record_outcome_rejects_empty_domain() {
        let (database, _dir) = test_database("stat-empty").await;
        let repo = SiteStatisticRepo::new(database.pool().clone());
        assert!(matches!(
            repo.record_outcome("  https://  ", true, 100).await,
            Err(StorageError::InvalidData(_))
        ));
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_outcomes_are_all_counted_and_note_stays_bounded() {
        let dir = temp_dir("stat-concurrent");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        seed_site(&database, "concurrent.example.com").await;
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
            .expect("lookup")
            .expect("stat exists");
        assert_eq!(record.success, 10);
        assert_eq!(record.fail, 10);
        let note = record
            .note
            .as_ref()
            .and_then(Value::as_object)
            .expect("note");
        assert_eq!(note.len(), MAX_STAT_SAMPLES);
        let _ = json!({});
        database.close().await;
    }

    #[test]
    fn trim_samples_orders_timestamp_before_hash_numerically() {
        let mut note = Map::new();
        note.insert("10#000000000001".to_owned(), json!(100));
        for index in 0..MAX_STAT_SAMPLES {
            note.insert(format!("9#{index:012}"), json!(index));
        }
        assert_eq!(note.len(), MAX_STAT_SAMPLES + 1);
        trim_samples(&mut note);
        assert_eq!(note.len(), MAX_STAT_SAMPLES);
        assert!(
            note.contains_key("10#000000000001"),
            "numeric timestamp 10 is newer than timestamp 9"
        );
        assert!(
            !note.contains_key("9#000000000000"),
            "oldest timestamp 9 sample should be evicted first"
        );
    }
}
