//! Redis-backed [`L1Cache`] implementation.
//!
//! [`RedisL1Cache`] wraps a [`redis::aio::ConnectionManager`] (which handles
//! automatic reconnection) and prefixes every key with a configurable
//! namespace string (e.g. `"tt:l1"`) so multiple environments can share a
//! single Redis instance without key collisions.
//!
//! # At-rest encryption (SEC-2)
//!
//! By default the L1 value is the plaintext serialized [`crate::L1Entry`]
//! envelope (which carries the verbatim provider response). Wiring a
//! [`ResponseCodec`] via [`RedisL1Cache::with_response_codec`] seals the value
//! bytes on [`set`](RedisL1Cache::set) and opens them on
//! [`get`](RedisL1Cache::get). The per-org key is derived from the org the
//! gateway namespaces into the L1 key (`"{org_id}:{request_hash}"`; see
//! [`org_from_l1_key`]) — the [`L1Cache`] trait carries no org argument, so the
//! key is the org signal. Legacy plaintext values stay readable (fail-open).
//!
//! [`L1Cache`]: crate::L1Cache
//! [`org_from_l1_key`]: crate::org_from_l1_key

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use async_trait::async_trait;
use dashmap::DashMap;
use redis::AsyncCommands;
use uuid::Uuid;

use crate::response_codec::{org_from_l1_key, L1Open, ResponseCodec};
use crate::{CacheError, L1Cache, L1PurgeResult};

/// Purge fences outlive the longest accepted L1 TTL (30 days) so an unindexed
/// pre-rollout value cannot become readable again after its account is erased.
const ORG_PURGE_FENCE_SECS: u64 = 35 * 24 * 60 * 60;
const PURGE_KEYS_PER_BATCH: usize = 1_000;
const PURGE_BATCHES_PER_CALL: usize = 10;

/// Prune expired scores from an org's index sorted set at most once every 60s…
const PRUNE_INTERVAL_SECS: u64 = 60;
/// …or once every 64 writes per org, whichever comes first.
const PRUNE_WRITE_INTERVAL: u32 = 64;
/// Buffer added to value TTL when refreshing the org index key's `EXPIRE`
/// (48h = 24h post-value safety margin + 24h debounce slack).
/// Must match the literal `172800` in [`INDEXED_SET_LUA`].
const INDEX_TTL_BUFFER_SECS: u64 = 48 * 60 * 60;
/// Minimum post-value safety margin preserved at all times (24h, matching the
/// pre-debounce `ttl + 86400` guarantee).
const INDEX_TTL_MIN_MARGIN_SECS: u64 = 24 * 60 * 60;
/// Safety heartbeat for `EXPIRE`: refresh at least once per hour per org so
/// the index key recovers quickly if Redis evicted it under memory pressure.
const INDEX_TTL_HEARTBEAT_SECS: u64 = 60 * 60;
/// Upper bound on per-org maintenance entries held in memory.
const MAX_TRACKED_ORGS: usize = 100_000;
/// Sentinel indicating no capacity sweep has executed yet.
const NEVER_SWEPT: u64 = u64::MAX;

const INDEXED_SET_LUA: &str = r#"
if redis.call('EXISTS', KEYS[3]) == 1 then
  return 0
end
local ttl = tonumber(ARGV[2])
local now = tonumber(ARGV[3])
redis.call('SET', KEYS[1], ARGV[1], 'EX', ttl)
if tonumber(ARGV[4]) == 1 then
  redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', now)
end
redis.call('ZADD', KEYS[2], now + ttl, KEYS[1])
if tonumber(ARGV[5]) == 1 then
  local desired = ttl + 172800
  local index_ttl = redis.call('TTL', KEYS[2])
  if index_ttl < desired then
    redis.call('EXPIRE', KEYS[2], desired)
  end
end
return 1
"#;

const INDEXED_DELETE_LUA: &str = r#"
local deleted = redis.call('DEL', KEYS[1])
redis.call('ZREM', KEYS[2], KEYS[1])
return deleted
"#;

const ORG_PURGE_LUA: &str = r#"
redis.call('SET', KEYS[2], '1', 'EX', ARGV[1])
local members = redis.call('ZRANGE', KEYS[1], 0, tonumber(ARGV[2]) - 1)
local deleted = 0
if #members > 0 then
  deleted = redis.call('DEL', unpack(members))
  redis.call('ZREM', KEYS[1], unpack(members))
end
local remaining = redis.call('ZCARD', KEYS[1])
if remaining == 0 then
  redis.call('DEL', KEYS[1])
end
return {remaining == 0 and 1 or 0, deleted}
"#;

fn indexed_set_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(INDEXED_SET_LUA))
}

fn indexed_delete_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(INDEXED_DELETE_LUA))
}

fn org_purge_script() -> &'static redis::Script {
    static SCRIPT: OnceLock<redis::Script> = OnceLock::new();
    SCRIPT.get_or_init(|| redis::Script::new(ORG_PURGE_LUA))
}

#[derive(Debug, Clone, Copy)]
struct OrgIndexState {
    last_prune_at: u64,
    writes_since_prune: u32,
    last_ttl_refresh_at: u64,
    extended_until: u64,
    last_seen_at: u64,
}

/// Per-org debounce tracker for Redis sorted-set index maintenance.
///
/// Decouples hot-path L1 writes from redundant `ZREMRANGEBYSCORE`, `TTL`, and
/// `EXPIRE` Redis commands inside [`INDEXED_SET_LUA`] while preserving:
/// - periodic pruning (every 60s or 64 writes per org),
/// - index TTL safety (48h buffer on first write, whenever a larger TTL would
///   erode the 24h post-value safety margin, or on a 1h eviction-recovery
///   heartbeat), and
/// - bounded memory (capped at [`MAX_TRACKED_ORGS`] entries; when full, idle
///   orgs are opportunistically swept and untracked orgs fail safe by running
///   full maintenance).
pub(crate) struct OrgIndexMaintenance {
    orgs: DashMap<Uuid, OrgIndexState>,
    epoch: Instant,
    max_entries: usize,
    last_sweep_at: AtomicU64,
}

impl OrgIndexMaintenance {
    fn new() -> Self {
        Self::with_max_entries(MAX_TRACKED_ORGS)
    }

    fn with_max_entries(max_entries: usize) -> Self {
        Self {
            orgs: DashMap::new(),
            epoch: Instant::now(),
            max_entries,
            last_sweep_at: AtomicU64::new(NEVER_SWEPT),
        }
    }

    /// Record a write for `org_id` with `ttl_secs` using the monotonic clock,
    /// returning `(prune_flag, refresh_ttl_flag)`.
    fn record_write(&self, org_id: Uuid, ttl_secs: u64) -> (bool, bool) {
        self.record_write_at(org_id, ttl_secs, self.epoch.elapsed().as_secs())
    }

    /// Pure deterministic core of [`Self::record_write`] accepting monotonic
    /// seconds `now_secs` directly for offline unit testing.
    pub(crate) fn record_write_at(
        &self,
        org_id: Uuid,
        ttl_secs: u64,
        now_secs: u64,
    ) -> (bool, bool) {
        if let Some(mut entry) = self.orgs.get_mut(&org_id) {
            let state = entry.value_mut();
            state.last_seen_at = now_secs;
            state.writes_since_prune = state.writes_since_prune.saturating_add(1);

            let prune = state.writes_since_prune >= PRUNE_WRITE_INTERVAL
                || now_secs.saturating_sub(state.last_prune_at) >= PRUNE_INTERVAL_SECS;
            if prune {
                state.writes_since_prune = 0;
                state.last_prune_at = now_secs;
            }

            let needed_horizon = now_secs
                .saturating_add(ttl_secs)
                .saturating_add(INDEX_TTL_MIN_MARGIN_SECS);
            let refresh_ttl = needed_horizon > state.extended_until
                || now_secs.saturating_sub(state.last_ttl_refresh_at) >= INDEX_TTL_HEARTBEAT_SECS;
            if refresh_ttl {
                state.last_ttl_refresh_at = now_secs;
                state.extended_until = now_secs
                    .saturating_add(ttl_secs)
                    .saturating_add(INDEX_TTL_BUFFER_SECS);
            }

            return (prune, refresh_ttl);
        }

        // First write seen for this org: always prune + refresh index TTL.
        if self.max_entries == 0 {
            return (true, true);
        }

        if self.orgs.len() >= self.max_entries {
            let prev_sweep = self.last_sweep_at.load(Ordering::Relaxed);
            let can_sweep = prev_sweep == NEVER_SWEPT
                || now_secs.saturating_sub(prev_sweep) >= PRUNE_INTERVAL_SECS;
            if can_sweep
                && self
                    .last_sweep_at
                    .compare_exchange(prev_sweep, now_secs, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                self.orgs.retain(|_, s| {
                    now_secs.saturating_sub(s.last_seen_at) < INDEX_TTL_HEARTBEAT_SECS
                });
            }
            if self.orgs.len() >= self.max_entries {
                // Still at capacity after sweep: fail safe without growing map.
                return (true, true);
            }
        }

        self.orgs.insert(
            org_id,
            OrgIndexState {
                last_prune_at: now_secs,
                writes_since_prune: 0,
                last_ttl_refresh_at: now_secs,
                extended_until: now_secs
                    .saturating_add(ttl_secs)
                    .saturating_add(INDEX_TTL_BUFFER_SECS),
                last_seen_at: now_secs,
            },
        );
        (true, true)
    }

    /// Drop tracked state for `org_id` (e.g. after `purge_org` or a failed
    /// maintenance write) so the next write runs full maintenance.
    pub(crate) fn remove(&self, org_id: Uuid) {
        self.orgs.remove(&org_id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.orgs.len()
    }
}

/// Decoded 2-key `MGET` result (`value`, `org_purge_fence`).
type MgetPair = (Option<Vec<u8>>, Option<Vec<u8>>);
/// Decoded 3-key `MGET` result (`value_a`, `value_b`, `org_purge_fence`).
type MgetTriple = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// Build the legacy pre-index key for untagged (nil-org) values.
fn format_legacy_full_key(namespace: &str, key: &str) -> String {
    format!("{namespace}:{key}")
}

/// Build the Redis key for an L1 value, tagging non-nil orgs with `{org_id}`
/// so value, index, and purge-fence keys land on the same Redis Cluster slot.
fn format_full_key(namespace: &str, key: &str, org_id: Uuid) -> String {
    if org_id.is_nil() {
        format_legacy_full_key(namespace, key)
    } else {
        format!("{namespace}:{{{org_id}}}:{key}")
    }
}

fn format_org_index_key(namespace: &str, org_id: Uuid) -> String {
    format!("{namespace}:{{{org_id}}}:org-index:v1")
}

fn format_org_fence_key(namespace: &str, org_id: Uuid) -> String {
    format!("{namespace}:{{{org_id}}}:org-purge-fence:v1")
}

/// Apply the configured at-rest response codec (SEC-2) to raw L1 bytes.
fn decode_l1_value(
    codec: Option<&ResponseCodec>,
    org_id: Uuid,
    key: &str,
    raw: Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let bytes = raw?;
    let Some(codec) = codec else {
        return (!ResponseCodec::is_encrypted_l1(&bytes)).then_some(bytes);
    };
    match codec.open_l1_value(org_id, key, &bytes) {
        L1Open::Plaintext => Some(bytes),
        L1Open::Decrypted(plain) => Some(plain),
        // Sealed but unreadable (wrong key) → treat as a miss.
        L1Open::Undecryptable => None,
    }
}

/// A Redis-backed L1 exact-match cache.
///
/// Construct via [`RedisL1Cache::connect`].
pub struct RedisL1Cache {
    /// Connection manager — cheap to clone; each command clones internally.
    conn: redis::aio::ConnectionManager,
    /// Key namespace prefix, e.g. `"tt:l1"`.
    namespace: String,
    /// Optional at-rest value codec (SEC-2). `None` = plaintext (default).
    response_codec: Option<ResponseCodec>,
    /// Orgs whose writes are dropped (the per-org "do not cache" hook).
    no_cache_orgs: Arc<HashSet<Uuid>>,
    /// Per-org debounce tracker for `ZREMRANGEBYSCORE` and index `EXPIRE`.
    index_maintenance: OrgIndexMaintenance,
}

impl RedisL1Cache {
    /// Connect to the Redis instance at `url` and return a ready cache handle.
    ///
    /// `namespace` is prepended to every key as `{namespace}:{key}`.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError::Redis`] if the URL is invalid or the initial
    /// connection attempt fails.
    pub async fn connect(url: &str, namespace: impl Into<String>) -> Result<Self, CacheError> {
        let client = redis::Client::open(url)?;
        let conn = redis::aio::ConnectionManager::new(client).await?;
        Ok(Self {
            conn,
            namespace: namespace.into(),
            response_codec: None,
            no_cache_orgs: Arc::new(HashSet::new()),
            index_maintenance: OrgIndexMaintenance::new(),
        })
    }

    /// Clone the multiplexed connection manager for another atomic Redis
    /// primitive in the same process. This reuses the existing socket pool.
    #[must_use]
    pub fn connection_manager(&self) -> redis::aio::ConnectionManager {
        self.conn.clone()
    }

    /// Enable at-rest encryption of L1 values (SEC-2). The per-org key is
    /// derived from the org parsed out of the (gateway-namespaced) L1 key. See
    /// the module docs. Default (un-wired) is plaintext, identical to today.
    /// Wiring this ON at the gateway is a one-line follow-up in `tt-cli`.
    #[must_use]
    pub fn with_response_codec(mut self, codec: ResponseCodec) -> Self {
        self.response_codec = Some(codec);
        self
    }

    /// Skip caching entirely for `orgs` (the per-org "do not cache" hook):
    /// [`set`](RedisL1Cache::set) is a silent no-op for a key whose namespaced
    /// org (see [`org_from_l1_key`]) is listed.
    #[must_use]
    pub fn with_no_cache_orgs(mut self, orgs: HashSet<Uuid>) -> Self {
        self.no_cache_orgs = Arc::new(orgs);
        self
    }

    /// Build the legacy pre-index key. New tenant values deliberately use a
    /// Redis hash tag so value/index/fence commands remain cluster-safe.
    fn legacy_full_key(&self, key: &str) -> String {
        format_legacy_full_key(&self.namespace, key)
    }

    fn full_key(&self, key: &str, org_id: Uuid) -> String {
        format_full_key(&self.namespace, key, org_id)
    }

    fn org_index_key(&self, org_id: Uuid) -> String {
        format_org_index_key(&self.namespace, org_id)
    }

    fn org_fence_key(&self, org_id: Uuid) -> String {
        format_org_fence_key(&self.namespace, org_id)
    }
}

#[async_trait]
impl L1Cache for RedisL1Cache {
    /// Fetch a cached value by `key`.  Returns `None` when the key is absent
    /// or has expired. With a wired codec, decrypts the value; a sealed value
    /// that does not authenticate is a miss; legacy plaintext follows codec policy.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let org_id = org_from_l1_key(key);
        let full = self.full_key(key, org_id);
        // ConnectionManager requires &mut; clone is O(1) (Arc clone).
        let raw: Option<Vec<u8>> = if org_id.is_nil() {
            self.conn.clone().get(&full).await?
        } else {
            // Single atomic MGET (1 cmd, cluster-safe via shared `{org_id}`
            // hash tag) replaces the 3-cmd Lua script (EVALSHA + EXISTS + GET).
            let (val, fence): MgetPair = redis::cmd("MGET")
                .arg(&full)
                .arg(self.org_fence_key(org_id))
                .query_async(&mut self.conn.clone())
                .await?;
            if fence.is_some() {
                return Ok(None);
            }
            val
        };
        Ok(decode_l1_value(
            self.response_codec.as_ref(),
            org_id,
            key,
            raw,
        ))
    }

    /// Batch-fetch two keys in one atomic `MGET` when both parse to the same
    /// non-nil org (all three keys share `{org_id}` so `MGET` is cluster-safe).
    /// Collapses negative + positive L1 lookups from 2 RTTs into 1 cmd / 1 RTT.
    /// Falls back to sequential `get` when orgs differ or are nil.
    async fn get_pair(
        &self,
        key_a: &str,
        key_b: &str,
    ) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), CacheError> {
        let org_a = org_from_l1_key(key_a);
        let org_b = org_from_l1_key(key_b);
        if org_a.is_nil() || org_a != org_b {
            let a = self.get(key_a).await?;
            let b = self.get(key_b).await?;
            return Ok((a, b));
        }
        let full_a = self.full_key(key_a, org_a);
        let full_b = self.full_key(key_b, org_a);
        let (val_a, val_b, fence): MgetTriple = redis::cmd("MGET")
            .arg(&full_a)
            .arg(&full_b)
            .arg(self.org_fence_key(org_a))
            .query_async(&mut self.conn.clone())
            .await?;
        if fence.is_some() {
            return Ok((None, None));
        }
        Ok((
            decode_l1_value(self.response_codec.as_ref(), org_a, key_a, val_a),
            decode_l1_value(self.response_codec.as_ref(), org_a, key_b, val_b),
        ))
    }

    /// Store `value` under `key` with a TTL of `ttl_secs` seconds. With a wired
    /// codec, the value is sealed at rest before storage.
    async fn set(&self, key: &str, value: &[u8], ttl_secs: u64) -> Result<(), CacheError> {
        let org_id = org_from_l1_key(key);
        // Per-org "do not cache" hook.
        if self.no_cache_orgs.contains(&org_id) {
            return Ok(());
        }
        let sealed;
        let payload: &[u8] = match self.response_codec.as_ref() {
            Some(codec) => {
                sealed = codec.seal_l1_value(org_id, key, value)?;
                &sealed
            }
            None => value,
        };
        let full = self.full_key(key, org_id);
        if org_id.is_nil() {
            let _: () = self.conn.clone().set_ex(&full, payload, ttl_secs).await?;
        } else {
            let now = chrono::Utc::now().timestamp();
            let (prune, refresh_ttl) = self.index_maintenance.record_write(org_id, ttl_secs);
            let res: Result<i64, redis::RedisError> = indexed_set_script()
                .key(&full)
                .key(self.org_index_key(org_id))
                .key(self.org_fence_key(org_id))
                .arg(payload)
                .arg(ttl_secs)
                .arg(now)
                .arg(u8::from(prune))
                .arg(u8::from(refresh_ttl))
                .invoke_async(&mut self.conn.clone())
                .await;
            if let Err(err) = res {
                // If a maintenance write did not reach Redis, drop the cached
                // state so the next successful write definitely refreshes TTL
                // and prunes the org index.
                if prune || refresh_ttl {
                    self.index_maintenance.remove(org_id);
                }
                return Err(err.into());
            }
        }
        Ok(())
    }

    /// Delete `key` from the cache.  A no-op if the key does not exist.
    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let org_id = org_from_l1_key(key);
        let full = self.full_key(key, org_id);
        if org_id.is_nil() {
            let _: () = self.conn.clone().del(&full).await?;
        } else {
            let _: i64 = indexed_delete_script()
                .key(&full)
                .key(self.org_index_key(org_id))
                .invoke_async(&mut self.conn.clone())
                .await?;
            // Best-effort removal of the pre-index rollout key. New readers do
            // not fall back to it, and the account fence covers indexed reads.
            let _: () = self.conn.clone().del(self.legacy_full_key(key)).await?;
        }
        Ok(())
    }

    async fn purge_org(&self, org_id: Uuid) -> Result<L1PurgeResult, CacheError> {
        if org_id.is_nil() {
            return Ok(L1PurgeResult {
                complete: true,
                deleted: 0,
            });
        }
        self.index_maintenance.remove(org_id);
        let index = self.org_index_key(org_id);
        let fence = self.org_fence_key(org_id);
        let mut deleted = 0usize;
        for _ in 0..PURGE_BATCHES_PER_CALL {
            let result: (i64, i64) = org_purge_script()
                .key(&index)
                .key(&fence)
                .arg(ORG_PURGE_FENCE_SECS)
                .arg(PURGE_KEYS_PER_BATCH)
                .invoke_async(&mut self.conn.clone())
                .await?;
            deleted = deleted.saturating_add(usize::try_from(result.1).unwrap_or(usize::MAX));
            if result.0 == 1 {
                return Ok(L1PurgeResult {
                    complete: true,
                    deleted,
                });
            }
        }
        Ok(L1PurgeResult {
            complete: false,
            deleted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::InMemoryL1Cache;

    fn extract_redis_hash_tag(key: &str) -> Option<&str> {
        let start = key.find('{')?;
        let rest = &key[start + 1..];
        let end = rest.find('}')?;
        (end > 0).then_some(&rest[..end])
    }

    #[test]
    fn org_index_maintenance_first_write_prunes_and_refreshes() {
        let tracker = OrgIndexMaintenance::new();
        let org = Uuid::from_u128(1);
        assert_eq!(tracker.record_write_at(org, 86_400, 1_000), (true, true));
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn org_index_maintenance_debounces_within_window_and_triggers_on_64th_write() {
        let tracker = OrgIndexMaintenance::new();
        let org = Uuid::from_u128(2);

        // First write initializes state and runs both prune + TTL refresh.
        assert_eq!(tracker.record_write_at(org, 86_400, 100), (true, true));

        // Subsequent 63 writes within 60s and same TTL run neither prune nor TTL refresh.
        for i in 1..PRUNE_WRITE_INTERVAL {
            assert_eq!(
                tracker.record_write_at(org, 86_400, 100 + u64::from(i % 50)),
                (false, false),
                "write #{i} after prune should be debounced"
            );
        }

        // 64th subsequent write triggers prune only (still well inside TTL horizon & 1h heartbeat).
        assert_eq!(tracker.record_write_at(org, 86_400, 150), (true, false));

        // Immediately after that prune, counter resets and next write is debounced again.
        assert_eq!(tracker.record_write_at(org, 86_400, 151), (false, false));
    }

    #[test]
    fn org_index_maintenance_triggers_prune_after_60_seconds() {
        let tracker = OrgIndexMaintenance::new();
        let org = Uuid::from_u128(3);

        assert_eq!(tracker.record_write_at(org, 86_400, 1_000), (true, true));
        // 59 seconds later: still debounced.
        assert_eq!(tracker.record_write_at(org, 86_400, 1_059), (false, false));
        // 60 seconds later: prune triggers, TTL refresh stays debounced.
        assert_eq!(tracker.record_write_at(org, 86_400, 1_060), (true, false));
        // 1 second after that prune: debounced again.
        assert_eq!(tracker.record_write_at(org, 86_400, 1_061), (false, false));
    }

    #[test]
    fn org_index_maintenance_refreshes_on_larger_ttl_and_1h_heartbeat() {
        let tracker = OrgIndexMaintenance::new();
        let org = Uuid::from_u128(4);

        // Initial 24h write sets horizon = 100 + 86_400 + 172_800 = 259_300.
        assert_eq!(tracker.record_write_at(org, 86_400, 100), (true, true));
        // Shorter write (60s negative cache) stays debounced.
        assert_eq!(tracker.record_write_at(org, 60, 105), (false, false));
        // Same 24h write stays debounced.
        assert_eq!(tracker.record_write_at(org, 86_400, 110), (false, false));

        // Larger TTL (7d = 604_800s) exceeds previously extended horizon → refreshes TTL!
        assert_eq!(tracker.record_write_at(org, 604_800, 115), (false, true));
        // Next 7d write is now covered by the extended horizon.
        assert_eq!(tracker.record_write_at(org, 604_800, 120), (false, false));

        // 59m59s after the TTL refresh at t=115 (t=3_714): heartbeat not yet due
        // (prune fires because >60s elapsed since last prune at t=100).
        assert_eq!(tracker.record_write_at(org, 86_400, 3_714), (true, false));
        // Exactly 1h after the TTL refresh at t=115 (t=3_715): 1h safety heartbeat fires!
        assert_eq!(tracker.record_write_at(org, 86_400, 3_715), (false, true));
        // Immediately after heartbeat: debounced again.
        assert_eq!(tracker.record_write_at(org, 86_400, 3_716), (false, false));
    }

    #[test]
    fn org_index_maintenance_respects_memory_cap_and_sweeps_idle_orgs() {
        let tracker = OrgIndexMaintenance::with_max_entries(4);
        let orgs: Vec<Uuid> = (1..=5).map(Uuid::from_u128).collect();

        // Fill up to cap (4 orgs) at t=100.
        for &org in &orgs[..4] {
            assert_eq!(tracker.record_write_at(org, 86_400, 100), (true, true));
        }
        assert_eq!(tracker.len(), 4);

        // 5th org at t=105: cap reached and existing orgs are active → fails safe
        // with (true, true) without exceeding max_entries.
        assert_eq!(tracker.record_write_at(orgs[4], 86_400, 105), (true, true));
        assert_eq!(tracker.len(), 4);
        // Existing tracked orgs remain debounced.
        assert_eq!(
            tracker.record_write_at(orgs[0], 86_400, 110),
            (false, false)
        );
        // Untracked 5th org keeps failing safe while cap is saturated.
        assert_eq!(tracker.record_write_at(orgs[4], 86_400, 111), (true, true));
        assert_eq!(tracker.len(), 4);

        // Advance past 1h idle threshold (t=100 + 3600 + 100 = 3800):
        // orgs[0..4] are idle >= 1h, so the opportunistic sweep evicts them and
        // tracks orgs[4].
        assert_eq!(
            tracker.record_write_at(orgs[4], 86_400, 3_800),
            (true, true)
        );
        assert_eq!(tracker.len(), 1);
        assert_eq!(
            tracker.record_write_at(orgs[4], 86_400, 3_801),
            (false, false)
        );
    }

    #[test]
    fn org_index_maintenance_remove_and_zero_cap_behave_safely() {
        let tracker = OrgIndexMaintenance::new();
        let org = Uuid::from_u128(42);
        assert_eq!(tracker.record_write_at(org, 86_400, 10), (true, true));
        assert_eq!(tracker.record_write_at(org, 86_400, 11), (false, false));

        tracker.remove(org);
        assert_eq!(tracker.len(), 0);
        assert_eq!(tracker.record_write_at(org, 86_400, 12), (true, true));

        let zero = OrgIndexMaintenance::with_max_entries(0);
        assert_eq!(zero.record_write_at(org, 86_400, 10), (true, true));
        assert_eq!(zero.len(), 0);
    }

    #[test]
    fn cluster_hash_tags_align_for_positive_negative_and_fence_keys() {
        let org = Uuid::from_u128(0xdead_beef_cafe);
        let pos_key = format!("{org}:abc123");
        let neg_key = format!("neg:{org}:abc123");

        assert_eq!(org_from_l1_key(&pos_key), org);
        assert_eq!(org_from_l1_key(&neg_key), org);

        let full_pos = format_full_key("tt:l1", &pos_key, org);
        let full_neg = format_full_key("tt:l1", &neg_key, org);
        let fence = format_org_fence_key("tt:l1", org);
        let index = format_org_index_key("tt:l1", org);

        let expected_tag = org.to_string();
        assert_eq!(
            extract_redis_hash_tag(&full_pos),
            Some(expected_tag.as_str())
        );
        assert_eq!(
            extract_redis_hash_tag(&full_neg),
            Some(expected_tag.as_str())
        );
        assert_eq!(extract_redis_hash_tag(&fence), Some(expected_tag.as_str()));
        assert_eq!(extract_redis_hash_tag(&index), Some(expected_tag.as_str()));

        // Nil-org keys stay on the legacy untagged format.
        let legacy = format_full_key("tt:l1", "revoked:key:abc", Uuid::nil());
        assert_eq!(legacy, "tt:l1:revoked:key:abc");
        assert_eq!(extract_redis_hash_tag(&legacy), None);
    }

    #[test]
    fn mget_tuple_decoding_handles_nil_and_bulk_values() {
        use redis::{from_redis_value, Value};

        let pair_hit: MgetPair = from_redis_value(Value::Array(vec![
            Value::BulkString(b"payload".to_vec()),
            Value::Nil,
        ]))
        .expect("decode 2-element MGET hit");
        assert_eq!(pair_hit, (Some(b"payload".to_vec()), None));

        let pair_fenced: MgetPair = from_redis_value(Value::Array(vec![
            Value::BulkString(b"payload".to_vec()),
            Value::BulkString(b"1".to_vec()),
        ]))
        .expect("decode 2-element MGET fenced");
        assert_eq!(
            pair_fenced,
            (Some(b"payload".to_vec()), Some(b"1".to_vec()))
        );

        let triple: MgetTriple = from_redis_value(Value::Array(vec![
            Value::Nil,
            Value::BulkString(b"pos".to_vec()),
            Value::Nil,
        ]))
        .expect("decode 3-element MGET");
        assert_eq!(triple, (None, Some(b"pos".to_vec()), None));

        let triple_all_nil: MgetTriple =
            from_redis_value(Value::Array(vec![Value::Nil, Value::Nil, Value::Nil]))
                .expect("decode 3-element MGET all nil");
        assert_eq!(triple_all_nil, (None, None, None));
    }

    #[test]
    fn cached_scripts_are_static_and_preserve_invariants() {
        assert!(std::ptr::eq(indexed_set_script(), indexed_set_script()));
        assert!(std::ptr::eq(
            indexed_delete_script(),
            indexed_delete_script()
        ));
        assert!(std::ptr::eq(org_purge_script(), org_purge_script()));

        // Valid 40-char hex SHA-1 digests computed once by redis::Script.
        for script in [
            indexed_set_script(),
            indexed_delete_script(),
            org_purge_script(),
        ] {
            assert_eq!(script.get_hash().len(), 40);
        }

        // INDEXED_SET_LUA must keep the atomic EXISTS fence check before SET,
        // gate ZREMRANGEBYSCORE on ARGV[4], and gate TTL/EXPIRE (with 48h buffer)
        // on ARGV[5].
        let exists_pos = INDEXED_SET_LUA.find("EXISTS").unwrap();
        let set_pos = INDEXED_SET_LUA.find("'SET'").unwrap();
        assert!(exists_pos < set_pos, "fence check must precede SET");
        assert_eq!(INDEX_TTL_BUFFER_SECS, 172_800);
        assert!(INDEXED_SET_LUA.contains("172800"));
        assert!(INDEXED_SET_LUA.contains("ARGV[4]"));
        assert!(INDEXED_SET_LUA.contains("ARGV[5]"));
    }

    #[test]
    fn decode_l1_value_matches_codec_policies() {
        let org = Uuid::from_u128(7);
        let key = format!("{org}:hash");
        let plain = b"{\"ok\":true}".to_vec();
        let codec = ResponseCodec::new([9u8; 32]);
        let sealed = codec.seal_l1_value(org, &key, &plain).unwrap();

        // Plaintext without codec passes through; ciphertext without codec misses.
        assert_eq!(
            decode_l1_value(None, org, &key, Some(plain.clone())),
            Some(plain.clone())
        );
        assert_eq!(decode_l1_value(None, org, &key, Some(sealed.clone())), None);
        assert_eq!(decode_l1_value(None, org, &key, None), None);

        // Codec decrypts sealed value and allows legacy plaintext by default.
        assert_eq!(
            decode_l1_value(Some(&codec), org, &key, Some(sealed.clone())),
            Some(plain.clone())
        );
        assert_eq!(
            decode_l1_value(Some(&codec), org, &key, Some(plain.clone())),
            Some(plain.clone())
        );

        // Wrong key or strict codec rejecting plaintext both return None.
        let strict = ResponseCodec::new([9u8; 32]).reject_legacy_plaintext();
        assert_eq!(decode_l1_value(Some(&strict), org, &key, Some(plain)), None);
        let wrong = ResponseCodec::new([1u8; 32]);
        assert_eq!(decode_l1_value(Some(&wrong), org, &key, Some(sealed)), None);
    }

    #[tokio::test]
    async fn l1_cache_default_get_pair_fetches_both_keys_and_respects_purge() {
        let org = Uuid::from_u128(99);
        let neg_key = format!("neg:{org}:req1");
        let pos_key = format!("{org}:req1");
        let cache = InMemoryL1Cache::new().with_response_codec(ResponseCodec::new([5u8; 32]));

        assert_eq!(
            cache.get_pair(&neg_key, &pos_key).await.unwrap(),
            (None, None)
        );

        cache.set(&pos_key, b"pos-val", 60).await.unwrap();
        assert_eq!(
            cache.get_pair(&neg_key, &pos_key).await.unwrap(),
            (None, Some(b"pos-val".to_vec()))
        );

        cache.set(&neg_key, b"neg-val", 60).await.unwrap();
        assert_eq!(
            cache.get_pair(&neg_key, &pos_key).await.unwrap(),
            (Some(b"neg-val".to_vec()), Some(b"pos-val".to_vec()))
        );

        cache.purge_org(org).await.unwrap();
        assert_eq!(
            cache.get_pair(&neg_key, &pos_key).await.unwrap(),
            (None, None)
        );
    }
}
