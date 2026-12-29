use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

/// `SingleFlight` 在途表默认最多保留的条目数。
pub const DEFAULT_SINGLE_FLIGHT_MAX_ENTRIES: usize = 1024;

type SharedError = Arc<dyn Any + Send + Sync>;
type FlightResult<V> = Result<V, SharedError>;
type FlightMap<K, V> = Arc<Mutex<HashMap<K, Arc<Flight<V>>>>>;

/// 同一键的并发请求合并错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SingleFlightError<E> {
    /// 实际执行 loader 的调用失败；leader 与所有等待者共享同一个错误。
    #[error("singleflight loader failed: {0}")]
    Loader(E),
}

struct Flight<V> {
    sender: broadcast::Sender<FlightResult<V>>,
}

/// 有界的同键并发请求合并器。
///
/// 同一个 key 的并发 `run` 调用只会执行一次 loader，所有调用者共享 `Ok`
/// 或 `Err`。leader 的 future 被取消、panic 或正常完成时，RAII Drop guard
/// 都会移除在途条目；等待者观察到通道关闭后会重试并重新选举 leader。
/// 在途表达到 `max_entries` 时，新的 key 直接执行 loader（不合入在途表）。
pub struct SingleFlight<K, V> {
    flights: FlightMap<K, V>,
    max_entries: usize,
}

impl<K, V> Clone for SingleFlight<K, V> {
    fn clone(&self) -> Self {
        Self {
            flights: Arc::clone(&self.flights),
            max_entries: self.max_entries,
        }
    }
}

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> SingleFlight<K, V> {
    /// 创建在途表上限为 1024 的合并器。
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_entries(DEFAULT_SINGLE_FLIGHT_MAX_ENTRIES)
    }

    /// 创建具有自定义在途表上限的合并器（上限至少为 1）。
    #[must_use]
    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            flights: Arc::new(Mutex::new(HashMap::new())),
            max_entries: max_entries.max(1),
        }
    }

    /// 当前在途条目数。
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.lock_flights().len()
    }

    fn lock_flights(&self) -> std::sync::MutexGuard<'_, HashMap<K, Arc<Flight<V>>>> {
        self.flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

enum Claim<V> {
    Leader(Arc<Flight<V>>),
    Waiter(broadcast::Receiver<FlightResult<V>>),
    Bypass,
}

struct FlightGuard<K, V>
where
    K: Hash + Eq,
{
    flights: FlightMap<K, V>,
    key: K,
    flight: Arc<Flight<V>>,
}

impl<K, V> Drop for FlightGuard<K, V>
where
    K: Hash + Eq,
{
    fn drop(&mut self) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if flights
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
        {
            flights.remove(&self.key);
        }
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Hash + Eq + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn claim(&self, key: &K) -> Claim<V> {
        let mut flights = self.lock_flights();
        if let Some(flight) = flights.get(key) {
            return Claim::Waiter(flight.sender.subscribe());
        }
        if flights.len() >= self.max_entries {
            return Claim::Bypass;
        }
        let (sender, _receiver) = broadcast::channel(1);
        let flight = Arc::new(Flight { sender });
        flights.insert(key.clone(), Arc::clone(&flight));
        Claim::Leader(flight)
    }

    /// 以 `key` 合并并发调用，最多执行一次 `loader`。
    ///
    /// 等待者拿到的是 leader 结果的克隆；若 leader 被取消（future drop）或
    /// panic，等待者会重试并可能成为新的 leader。若同一 key 的 leader 以
    /// 不同的错误类型结束，等待者会重试执行自己的 loader。
    pub async fn run<F, Fut, E>(&self, key: K, loader: F) -> Result<V, SingleFlightError<E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
        E: Clone + Send + Sync + 'static,
    {
        loop {
            match self.claim(&key) {
                Claim::Waiter(mut receiver) => match receiver.recv().await {
                    Ok(Ok(value)) => return Ok(value),
                    Ok(Err(shared)) => {
                        if let Ok(error) = shared.downcast::<E>() {
                            return Err(SingleFlightError::Loader((*error).clone()));
                        }
                        // 错误类型不同：该次飞行已结束，重试并重新竞选 leader。
                    }
                    Err(broadcast::error::RecvError::Closed)
                    | Err(broadcast::error::RecvError::Lagged(_)) => {
                        // leader 被取消/panic 或落后：重试并重新竞选 leader。
                    }
                },
                Claim::Leader(flight) => {
                    let guard = FlightGuard {
                        flights: Arc::clone(&self.flights),
                        key: key.clone(),
                        flight: Arc::clone(&flight),
                    };
                    let result = loader().await;
                    // 先摘除在途条目再广播结果，避免新调用者订阅到一条已发送的消息。
                    drop(guard);
                    let shared = result
                        .clone()
                        .map_err(|error| Arc::new(error) as SharedError);
                    // 没有等待者时 send 会失败，属于正常情况。
                    let _ = flight.sender.send(shared);
                    return result.map_err(SingleFlightError::Loader);
                }
                Claim::Bypass => return loader().await.map_err(SingleFlightError::Loader),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{SingleFlight, SingleFlightError};

    async fn counting_loader(calls: Arc<AtomicUsize>) -> Result<u64, String> {
        calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(40)).await;
        Ok(7)
    }

    async fn failing_loader(calls: Arc<AtomicUsize>) -> Result<u64, String> {
        calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(40)).await;
        Err("boom".to_owned())
    }

    async fn pending_loader(calls: Arc<AtomicUsize>) -> Result<u64, String> {
        calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
        Ok(0)
    }

    async fn panicking_loader(calls: Arc<AtomicUsize>) -> Result<u64, String> {
        calls.fetch_add(1, Ordering::SeqCst);
        panic!("loader panics in test");
    }

    async fn wait_until(predicate: impl Fn() -> bool) {
        for _ in 0..200 {
            if predicate() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn thirty_two_concurrent_callers_execute_loader_once() {
        let flight: SingleFlight<String, u64> = SingleFlight::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                flight
                    .run("same-key".to_owned(), move || counting_loader(calls))
                    .await
            }));
        }
        for handle in handles {
            let result = handle.await.expect("task joins");
            assert_eq!(result, Ok(7));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "loader runs exactly once");
        assert_eq!(flight.in_flight(), 0, "no in-flight entry leaks");
    }

    #[tokio::test]
    async fn shared_error_is_cloned_to_all_waiters() {
        let flight: SingleFlight<String, u64> = SingleFlight::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                flight
                    .run("error-key".to_owned(), move || failing_loader(calls))
                    .await
            }));
        }
        for handle in handles {
            let result = handle.await.expect("task joins");
            assert_eq!(result, Err(SingleFlightError::Loader("boom".to_owned())));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "loader runs exactly once");
        assert_eq!(flight.in_flight(), 0);
    }

    #[tokio::test]
    async fn cancelled_leader_is_cleaned_up_and_next_call_reruns_loader() {
        let flight: SingleFlight<String, u64> = SingleFlight::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let leader = {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flight
                    .run("cancel-key".to_owned(), move || pending_loader(calls))
                    .await
            })
        };
        wait_until(|| flight.in_flight() == 1).await;
        assert_eq!(flight.in_flight(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        leader.abort();
        let _ = leader.await;
        wait_until(|| flight.in_flight() == 0).await;
        assert_eq!(flight.in_flight(), 0, "cancelled leader leaves no entry");

        let calls_after = Arc::clone(&calls);
        let value = flight
            .run("cancel-key".to_owned(), move || {
                counting_loader(calls_after)
            })
            .await;
        assert_eq!(value, Ok(7));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "subsequent call reruns loader"
        );
        assert_eq!(flight.in_flight(), 0);
    }

    #[tokio::test]
    async fn waiter_becomes_leader_after_leader_cancellation() {
        let flight: SingleFlight<String, u64> = SingleFlight::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let leader = {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flight
                    .run("handoff-key".to_owned(), move || pending_loader(calls))
                    .await
            })
        };
        wait_until(|| flight.in_flight() == 1).await;

        let waiter = {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flight
                    .run("handoff-key".to_owned(), move || counting_loader(calls))
                    .await
            })
        };
        // 给等待者时间订阅广播通道。
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        leader.abort();
        let _ = leader.await;
        let result = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter completes")
            .expect("waiter joins");
        assert_eq!(result, Ok(7), "waiter retries and becomes the new leader");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(flight.in_flight(), 0);
    }

    #[tokio::test]
    async fn panicking_leader_releases_in_flight_entry() {
        let flight: SingleFlight<String, u64> = SingleFlight::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let leader = {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flight
                    .run("panic-key".to_owned(), move || panicking_loader(calls))
                    .await
            })
        };
        assert!(leader.await.is_err(), "leader task panics");
        wait_until(|| flight.in_flight() == 0).await;
        assert_eq!(flight.in_flight(), 0, "panic unwind cleans the entry");

        let calls_after = Arc::clone(&calls);
        let value = flight
            .run("panic-key".to_owned(), move || counting_loader(calls_after))
            .await;
        assert_eq!(value, Ok(7));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn full_in_flight_map_bypasses_coalescing() {
        let flight: SingleFlight<String, u64> = SingleFlight::with_max_entries(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let leader = {
            let flight = flight.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flight
                    .run("first-key".to_owned(), move || pending_loader(calls))
                    .await
            })
        };
        wait_until(|| flight.in_flight() == 1).await;

        let direct = flight
            .run("second-key".to_owned(), || async { Ok::<u64, String>(42) })
            .await;
        assert_eq!(
            direct,
            Ok(42),
            "new key runs loader directly when map is full"
        );
        assert_eq!(flight.in_flight(), 1, "bypass does not insert into the map");

        leader.abort();
        let _ = leader.await;
        wait_until(|| flight.in_flight() == 0).await;
        assert_eq!(flight.in_flight(), 0);
    }
}
