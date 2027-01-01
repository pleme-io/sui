//! L2 GC-survival: decide which store paths the warm cache must capture.
//!
//! ── WHAT THIS CLOSES ──────────────────────────────────────────────────────
//! L2 is the single highest-value gap in atatame. `attic watch-store` used to provide it; attic was retired
//! 2026-07-31, and until something captures a newly-realized store path
//! before `nix-collect-garbage` reaches it, the warm store is a
//! within-session memo rather than a durable win.
//!
//! ── A RECONCILER, NOT AN EVENT STREAM ─────────────────────────────────────
//! attic watched inotify events. This diffs *state* instead, and that is a
//! deliberate upgrade rather than an implementation shortcut:
//!
//!   * it converges after a restart, a missed event, or a crash — an event
//!     stream loses whatever happened while it was down;
//!   * it captures paths that arrived by SUBSTITUTION, which no build hook
//!     ever sees. rio's post-build hook only pushes what rio BUILDS, so a
//!     substituted path has never been covered by anything;
//!   * "what is missing" is computed from the cache itself, so a push that
//!     failed is simply still missing next pass — retry needs no bookkeeping.
//!
//! ── WHY A BASELINE, AND WHY IT IS THE DEFAULT ─────────────────────────────
//! A pure reconciler would mirror the ENTIRE store on first run. Measured on
//! rio 2026-08-08: 60,025 store paths against 6,929 cached, so the first pass
//! would try to capture ~53,000 paths and grow a 12 GiB cache toward the size
//! of the whole store. That is not what the doctrine asks for — L2 is
//! *survival of newly-realized paths*, not a full mirror.
//!
//! So the watcher records a BASELINE at startup and captures only what
//! appears after it. `--initial-reconcile` starts from an empty baseline for
//! operators who do want the backfill, and `max_per_pass` bounds either mode
//! so a large build cannot turn one tick into an unbounded upload.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use sha2::{Digest as _, Sha256};

use sui_compat::hash::{HashAlgorithm, NixHash};
use sui_compat::store_path_scan::hash_part;

/// What a store path's entry says about it: its NAR hash and its
/// references, normalized so a local-store record and a published narinfo
/// compare equal exactly when they agree (hex vs nix32, absolute paths vs
/// basenames do not matter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathDigest([u8; 32]);

impl PathDigest {
    /// A digest from a NAR hash (`sha256:<hex|nix32>` or SRI) and references
    /// (absolute paths or basenames).
    #[must_use]
    pub fn new<'a>(nar_hash: &str, references: impl IntoIterator<Item = &'a str>) -> Self {
        let nar = NixHash::parse_any(HashAlgorithm::Sha256, nar_hash).ok().map(|h| h.digest);
        let references: BTreeSet<&str> = references.into_iter().filter_map(hash_part).collect();
        let mut h = Sha256::new();
        match nar {
            Some(d) => {
                h.update([1]);
                h.update(&d);
            }
            None => h.update([0]),
        }
        for r in references {
            h.update(r.as_bytes());
            h.update([0]);
        }
        Self(h.finalize().into())
    }

    /// The digest a published narinfo records; `None` when it does not parse.
    #[must_use]
    pub fn of_narinfo(text: &str) -> Option<Self> {
        let info = sui_compat::narinfo::NarInfo::parse(text).ok()?;
        Some(Self::new(&info.nar_hash, info.references.iter().map(String::as_str)))
    }
}

/// What this cache publishes for each path, read once per entry and then
/// kept current by the watcher's own captures.
#[derive(Debug, Default)]
pub struct Published {
    digests: HashMap<String, PathDigest>,
}

impl Published {
    /// Bring the map in line with `cached`: read the narinfo of each newly
    /// cached hash, forget hashes no longer cached. An unreadable entry is
    /// left out, so it is retried next pass.
    pub async fn refresh(&mut self, storage: &dyn crate::StorageBackend, cached: &HashSet<String>) {
        self.digests.retain(|h, _| cached.contains(h));
        for h in cached {
            if self.digests.contains_key(h) {
                continue;
            }
            if let Ok(Some(text)) = storage.get_narinfo(h).await
                && let Some(d) = PathDigest::of_narinfo(&text)
            {
                self.digests.insert(h.clone(), d);
            }
        }
    }

    /// Record what a capture just published.
    pub fn record(&mut self, hash: &str, digest: PathDigest) {
        self.digests.insert(hash.to_string(), digest);
    }

    /// The published digests.
    #[must_use]
    pub fn digests(&self) -> &HashMap<String, PathDigest> {
        &self.digests
    }
}

/// Paths admission refused, each with the local record it refused.
#[derive(Debug)]
pub struct Refused {
    held: HashMap<String, PathDigest>,
    order: VecDeque<String>,
    cap: usize,
}

impl Default for Refused {
    fn default() -> Self {
        Self::with_cap(crate::config::WatchConfig::default().max_held)
    }
}

impl Refused {
    #[must_use]
    pub fn with_cap(cap: usize) -> Self {
        Self { held: HashMap::new(), order: VecDeque::new(), cap }
    }

    /// Record that `hash`, with this local record, was refused.
    pub fn record(&mut self, hash: &str, digest: PathDigest) {
        if self.held.insert(hash.to_string(), digest).is_none() {
            self.order.push_back(hash.to_string());
        }
        while self.held.len() > self.cap {
            let Some(oldest) = self.order.pop_front() else { break };
            self.held.remove(&oldest);
        }
    }

    pub fn settle(&mut self, hash: &str, local: Option<PathDigest>) {
        if self.held.get(hash).is_some_and(|d| Some(*d) != local) {
            self.held.remove(hash);
            if self.order.len() > self.cap.saturating_mul(2).max(16) {
                let held = &self.held;
                self.order.retain(|h| held.contains_key(h));
            }
        }
    }

    #[must_use]
    pub fn contains(&self, hash: &str) -> bool {
        self.held.contains_key(hash)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.held.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    fn keys(&self) -> impl Iterator<Item = &String> {
        self.held.keys()
    }
}

/// Cached hashes whose published entry no longer agrees with the local
/// store's record of the path.
///
/// A path's record can change after it was published: `sui store
/// repair-references` adds the references an old scanner missed, a
/// re-registration corrects a NAR hash. Without this the cache keeps serving
/// the old entry forever, because `cached` alone says "done" (cid 2026-10-26:
/// rust-stable-with-components stayed published with no references after
/// its local record was repaired).
#[must_use]
pub fn stale_cached(
    published: &HashMap<String, PathDigest>,
    local: &HashMap<String, PathDigest>,
) -> HashSet<String> {
    published
        .iter()
        .filter(|(h, p)| local.get(*h).is_some_and(|l| l != *p))
        .map(|(h, _)| h.clone())
        .collect()
}

/// What a single capture pass should do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapturePlan {
    /// Store-path hashes to push this pass, bounded by `max_per_pass`.
    pub to_capture: Vec<String>,
    /// Candidates that did not fit this pass. They are NOT lost — the next
    /// pass recomputes from live state and picks them up. Reported so a
    /// persistently non-zero value tells the operator the interval is too
    /// long or the bound too small for this machine's build rate.
    pub deferred: usize,
}

/// Decide what to capture, from state alone.
///
/// `valid` are the hashes currently valid in the nix store, `cached` the
/// hashes the cache already holds, `baseline` the hashes that existed when
/// the watcher started (empty for a full backfill), `held` the hashes
/// [`Refused`] says admission will refuse again.
///
/// A candidate is a path not in `held` that is valid, not cached, and not in
/// the baseline, or a cached path in `stale` (see [`stale_cached`]): a stale entry is
/// re-captured whatever the baseline says, because the cache already serves
/// it and serves it wrong. Order is deterministic (sorted) so a bounded pass is reproducible rather
/// than dependent on hash-map iteration order — an operator re-running a pass
/// against unchanged state gets the same answer.
#[must_use]
pub fn plan_capture(
    valid: &[String],
    cached: &HashSet<String>,
    stale: &HashSet<String>,
    baseline: &HashSet<String>,
    held: &HashSet<String>,
    max_per_pass: usize,
) -> CapturePlan {
    let mut pick = Selection::new(max_per_pass);
    for h in valid {
        if !held.contains(h) && (stale.contains(h) || (!cached.contains(h) && !baseline.contains(h))) {
            pick.offer(h.clone(), h.clone());
        }
    }
    let (chosen, deferred) = pick.finish();
    CapturePlan {
        to_capture: chosen.into_iter().map(|(h, _)| h).collect(),
        deferred,
    }
}

#[derive(Debug)]
pub struct Selection {
    cap: usize,
    chosen: BTreeMap<String, String>,
    offered: usize,
}

impl Selection {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self { cap, chosen: BTreeMap::new(), offered: 0 }
    }

    pub fn offer(&mut self, hash: String, path: String) {
        if self.chosen.contains_key(&hash) {
            return;
        }
        self.offered += 1;
        self.chosen.insert(hash, path);
        if self.chosen.len() > self.cap {
            self.chosen.pop_last();
        }
    }

    #[must_use]
    pub fn finish(self) -> (Vec<(String, String)>, usize) {
        let deferred = self.offered - self.chosen.len();
        (self.chosen.into_iter().collect(), deferred)
    }
}

/// The next `n` of `all` after `after`, and where the pass after this one
/// resumes: `None` once the end is reached, so the round begins again.
#[must_use]
pub fn next_slice(all: &BTreeSet<&String>, after: Option<&str>, n: usize) -> (Vec<String>, Option<String>) {
    let mut rest = all.iter().skip_while(|h| after.is_some_and(|a| h.as_str() <= a));
    let slice: Vec<String> = rest.by_ref().take(n.max(1)).map(|h| (*h).clone()).collect();
    let resume = rest.next().and_then(|_| slice.last().cloned());
    (slice, resume)
}

pub async fn enforce_bound(
    storage: &crate::LocalStorage,
    max_bytes: std::num::NonZeroU64,
    baseline: &mut HashSet<String>,
) -> Result<crate::EvictResult, crate::CacheError> {
    let result = crate::gc::evict_to_size(storage, max_bytes).await?;
    baseline.extend(result.evicted.iter().cloned());
    Ok(result)
}

#[async_trait::async_trait]
pub trait LocalPaths: Send + Sync {
    async fn high_water(&self) -> Result<i64, crate::CacheError>;
    async fn page_after(&self, after: i64, limit: u64) -> Result<Vec<(i64, String)>, crate::CacheError>;
    async fn digests_of(&self, hashes: &[String]) -> Result<Vec<(String, String, Vec<String>)>, crate::CacheError>;
    async fn contains(&self, hash: &str) -> Result<bool, crate::CacheError>;
}

pub struct LocalUniverse<'a>(pub &'a dyn LocalPaths);

#[async_trait::async_trait]
impl sui_castore::RefUniverse for LocalUniverse<'_> {
    async fn is_real(&self, hash: &str) -> Result<bool, crate::CacheError> {
        self.0.contains(hash).await
    }
}

pub const PAGE_ROWS: u64 = 4096;
pub const RECORD_CHUNK: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassPlan {
    pub to_capture: Vec<(String, String)>,
    pub stale: HashSet<String>,
    pub scanned: usize,
    pub held: usize,
    pub deferred: usize,
    pub unread: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retained {
    pub published: usize,
    pub held: usize,
    pub evicted: usize,
}

#[derive(Debug)]
pub struct Watcher {
    since: i64,
    max_per_pass: usize,
    capture_derivations: bool,
    published: Published,
    refused: Refused,
    evicted: HashSet<String>,
    recheck_per_pass: usize,
    rechecked_to: Option<String>,
}

impl Watcher {
    pub async fn start(
        local: &dyn LocalPaths,
        initial_reconcile: bool,
        max_per_pass: usize,
        config: &crate::config::WatchConfig,
    ) -> Result<Self, crate::CacheError> {
        let since = if initial_reconcile { 0 } else { local.high_water().await? };
        Ok(Self {
            since,
            max_per_pass,
            capture_derivations: config.capture_derivations,
            published: Published::default(),
            refused: Refused::with_cap(config.max_held),
            evicted: HashSet::new(),
            recheck_per_pass: config.recheck_per_pass,
            rechecked_to: None,
        })
    }

    #[must_use]
    pub fn since(&self) -> i64 {
        self.since
    }

    #[must_use]
    pub fn retained(&self) -> Retained {
        Retained { published: self.published.digests.len(), held: self.refused.len(), evicted: self.evicted.len() }
    }

    fn admits(&self, path: &str) -> bool {
        self.capture_derivations || !path.ends_with(".drv")
    }

    pub async fn plan(
        &mut self,
        local: &dyn LocalPaths,
        storage: &dyn crate::StorageBackend,
    ) -> Result<PassPlan, crate::CacheError> {
        let cached: HashSet<String> = storage.list_narinfos().await.unwrap_or_default().into_iter().collect();
        self.published.refresh(storage, &cached).await;

        let settled: BTreeSet<&String> = self.published.digests.keys().chain(self.evicted.iter()).collect();
        let (slice, rechecked_to) = next_slice(&settled, self.rechecked_to.as_deref(), self.recheck_per_pass);
        let keys: Vec<String> =
            slice.into_iter().chain(self.refused.keys().cloned()).collect::<BTreeSet<String>>().into_iter().collect();
        self.rechecked_to = rechecked_to;
        let mut stale: BTreeMap<String, String> = BTreeMap::new();
        let mut unread = 0;
        for chunk in keys.chunks(RECORD_CHUNK) {
            let rows = match local.digests_of(chunk).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(target: "sui::cache_watch", error = %e, "local records unread; stale and held entries kept this pass");
                    unread += chunk.len();
                    continue;
                }
            };
            let found: HashMap<String, (String, PathDigest)> = rows
                .into_iter()
                .filter_map(|(path, nar, refs)| {
                    let hash = hash_part(&path)?.to_string();
                    let digest = PathDigest::new(&nar, refs.iter().map(String::as_str));
                    Some((hash, (path, digest)))
                })
                .collect();
            for h in chunk {
                let here = found.get(h);
                if let (Some((path, d)), Some(p)) = (here, self.published.digests.get(h))
                    && d != p
                {
                    stale.insert(h.clone(), path.clone());
                }
                self.refused.settle(h, here.map(|(_, d)| *d));
                if here.is_none() {
                    self.evicted.remove(h);
                }
            }
        }

        let mut pick = Selection::new(self.max_per_pass);
        for (h, path) in &stale {
            if !self.refused.contains(h) && self.admits(path) {
                pick.offer(h.clone(), path.clone());
            }
        }
        let mut after = self.since;
        let mut scanned = 0;
        loop {
            let page = local.page_after(after, PAGE_ROWS).await?;
            let Some((last, _)) = page.last() else { break };
            after = *last;
            scanned += page.len();
            let full = page.len() as u64 >= PAGE_ROWS;
            for (_, path) in page {
                let Some(h) = hash_part(&path) else { continue };
                if !self.admits(&path) || self.refused.contains(h) || cached.contains(h) || self.evicted.contains(h) {
                    continue;
                }
                pick.offer(h.to_string(), path);
            }
            if !full {
                break;
            }
        }
        let (to_capture, deferred) = pick.finish();
        Ok(PassPlan {
            to_capture,
            stale: stale.into_keys().collect(),
            scanned,
            held: self.refused.len(),
            deferred,
            unread,
        })
    }

    pub fn captured(&mut self, hash: &str, digest: PathDigest) {
        self.published.record(hash, digest);
    }

    pub fn refused(&mut self, hash: &str, digest: PathDigest) {
        self.refused.record(hash, digest);
    }

    pub async fn enforce_bound(
        &mut self,
        storage: &crate::LocalStorage,
        max_bytes: std::num::NonZeroU64,
    ) -> Result<crate::EvictResult, crate::CacheError> {
        enforce_bound(storage, max_bytes, &mut self.evicted).await
    }
}

/// Outcome of a capture pass, for the operator-facing line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WatchReport {
    /// Valid store paths considered.
    pub scanned: usize,
    /// Paths successfully pushed into the warm cache.
    pub captured: usize,
    /// Cached paths re-captured because their local record changed.
    pub recaptured: usize,
    /// Paths that failed to push. Non-fatal — a single bad path must never
    /// stop the watcher, or one unreadable path disables GC-survival for the
    /// whole machine.
    pub failed: usize,
    /// Paths skipped because admission refused their unchanged record.
    pub held: usize,
    /// Candidates that did not fit this pass.
    pub deferred: usize,
}

pub mod fixture {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::LocalPaths;
    use crate::CacheError;

    pub const NAR: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    pub struct MemPaths {
        paths: Vec<String>,
        by_hash: HashMap<String, usize>,
        lo: AtomicUsize,
        hi: AtomicUsize,
    }

    #[must_use]
    pub fn hash(i: usize) -> String {
        format!("{i:032}")
    }

    impl MemPaths {
        #[must_use]
        pub fn new(names: &[&str]) -> Self {
            let paths: Vec<String> = names.iter().enumerate().map(|(i, n)| format!("/nix/store/{}-{n}", hash(i))).collect();
            Self::of(paths)
        }

        #[must_use]
        pub fn sized(n: usize) -> Self {
            Self::of((0..n).map(|i| format!("/nix/store/{}-p{i}", hash(i))).collect())
        }

        fn of(paths: Vec<String>) -> Self {
            let by_hash = (0..paths.len()).map(|i| (hash(i), i)).collect();
            let hi = AtomicUsize::new(paths.len());
            Self { paths, by_hash, lo: AtomicUsize::new(0), hi }
        }

        pub fn show(&self, lo: usize, hi: usize) {
            self.lo.store(lo, Ordering::Relaxed);
            self.hi.store(hi.min(self.paths.len()), Ordering::Relaxed);
        }

        fn visible(&self, i: usize) -> bool {
            i >= self.lo.load(Ordering::Relaxed) && i < self.hi.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl LocalPaths for MemPaths {
        async fn high_water(&self) -> Result<i64, CacheError> {
            Ok(i64::try_from(self.hi.load(Ordering::Relaxed)).unwrap_or(i64::MAX))
        }

        async fn page_after(&self, after: i64, limit: u64) -> Result<Vec<(i64, String)>, CacheError> {
            let start = usize::try_from(after).unwrap_or(0).max(self.lo.load(Ordering::Relaxed));
            let end = self.hi.load(Ordering::Relaxed);
            Ok((start..end)
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .map(|i| (i64::try_from(i + 1).unwrap_or(i64::MAX), self.paths[i].clone()))
                .collect())
        }

        async fn digests_of(&self, hashes: &[String]) -> Result<Vec<(String, String, Vec<String>)>, CacheError> {
            Ok(hashes
                .iter()
                .filter_map(|h| self.by_hash.get(h).copied())
                .filter(|i| self.visible(*i))
                .map(|i| (self.paths[i].clone(), NAR.to_string(), Vec::new()))
                .collect())
        }

        async fn contains(&self, hash: &str) -> Result<bool, CacheError> {
            Ok(self.by_hash.get(hash).is_some_and(|i| self.visible(*i)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_evicted_path_still_valid_locally_is_not_captured_again() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::LocalStorage::new(dir.path());
        let text = "StorePath: /nix/store/gone-pkg\nURL: nar/gone.nar.zst\nCompression: zstd\nFileHash: sha256:aaaa\nFileSize: 1000\nNarHash: sha256:bbbb\nNarSize: 5000\nReferences: \n";
        crate::StorageBackend::put_nar(&storage, "nar/gone.nar.zst", &[0u8; 1000]).await.unwrap();
        crate::StorageBackend::put_narinfo(&storage, &sui_castore::AdmittedNarInfo::unchecked_fixture("gone", text)).await.unwrap();
        let mut baseline = HashSet::new();

        let result = enforce_bound(&storage, std::num::NonZeroU64::MIN, &mut baseline).await.unwrap();

        assert_eq!(result.evicted, ["gone"]);
        let plan = plan_capture(&v(&["gone"]), &HashSet::new(), &HashSet::new(), &baseline, &HashSet::new(), 10);
        assert!(plan.to_capture.is_empty(), "{plan:?}");
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }
    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    const H: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    const STD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";

    /// The cid receipt: the cache published rust-stable with no references;
    /// its local record was then repaired. The cached entry is stale and is
    /// re-captured, even though it is cached and in the baseline.
    #[test]
    fn every_settled_path_is_rechecked_within_one_round_and_no_pass_reads_them_all() {
        let names: Vec<String> = (0..10).map(|i| format!("h{i}")).collect();
        let all: BTreeSet<&String> = names.iter().collect();
        let (mut at, mut seen, mut sizes) = (None, Vec::new(), Vec::new());
        loop {
            let (slice, resume) = next_slice(&all, at.as_deref(), 4);
            sizes.push(slice.len());
            seen.extend(slice);
            at = resume;
            if at.is_none() {
                break;
            }
        }
        assert_eq!(sizes, [4, 4, 2]);
        assert_eq!(seen, names);
        assert_eq!(next_slice(&all, Some("zz"), 4), (Vec::new(), None));
        assert_eq!(next_slice(&all, None, 10), (names.clone(), None));
    }

    #[test]
    fn a_cached_path_whose_local_record_changed_is_recaptured() {
        let tool = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2".to_string();
        let published: HashMap<String, PathDigest> = [(tool.clone(), PathDigest::new(H, []))].into_iter().collect();
        let std_path = format!("/nix/store/{STD}-rust-std");
        let local: HashMap<String, PathDigest> =
            [(tool.clone(), PathDigest::new(H, [std_path.as_str()]))].into_iter().collect();
        let stale = stale_cached(&published, &local);
        assert_eq!(stale, set(&[&tool]));
        let plan = plan_capture(&v(&[&tool]), &set(&[&tool]), &stale, &set(&[&tool]), &set(&[]), 100);
        assert_eq!(plan.to_capture, v(&[&tool]));

        let agreed: HashMap<String, PathDigest> =
            [(tool.clone(), PathDigest::new(H, [format!("{STD}-rust-std").as_str()]))].into_iter().collect();
        assert!(stale_cached(&agreed, &local).is_empty(), "basename vs absolute is the same reference");
        assert!(stale_cached(&published, &HashMap::new()).is_empty(), "not valid locally: nothing to compare");
    }

    /// The published map reads each cached entry once, forgets what left
    /// the cache, and takes the watcher's own captures as the new truth.
    #[tokio::test]
    async fn the_published_map_follows_the_cache() {
        use crate::StorageBackend as _;
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::LocalStorage::new(dir.path());
        let e = sui_castore::storage::admission::fixture::entry(STD, "x", b"x", &[]);
        storage.put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture(STD, &e.text)).await.unwrap();
        let mut p = Published::default();
        p.refresh(&storage, &set(&[STD, "absent"])).await;
        assert_eq!(p.digests().len(), 1, "an unreadable entry is left out");
        assert_eq!(p.digests().get(STD), PathDigest::of_narinfo(&e.text).as_ref());
        p.record(STD, PathDigest::new(H, []));
        p.refresh(&storage, &set(&[STD])).await;
        assert_eq!(p.digests().get(STD), Some(&PathDigest::new(H, [])), "a recorded capture is not re-read");
        p.refresh(&storage, &set(&[])).await;
        assert!(p.digests().is_empty());
    }

    #[test]
    fn a_changed_nar_hash_is_stale_and_hex_vs_nix32_is_not() {
        let hex = "sha256:5df6e0e2761359d30a8275058e299fcc0381534545f55cf43e41983f5d4c9456";
        let digest = NixHash::parse_any(HashAlgorithm::Sha256, hex).unwrap();
        let nix32 = format!("sha256:{}", digest.to_nix32());
        assert_eq!(PathDigest::new(hex, []), PathDigest::new(&nix32, []));
        assert_ne!(PathDigest::new(hex, []), PathDigest::new(H, []));
        let text = format!(
            "StorePath: /nix/store/{STD}-x\nURL: nar/x.nar\nCompression: none\nFileHash: {H}\nFileSize: 1\n\
             NarHash: {nix32}\nNarSize: 1\nReferences: {STD}-x\n"
        );
        assert_eq!(PathDigest::of_narinfo(&text), Some(PathDigest::new(hex, [format!("/nix/store/{STD}-x").as_str()])));
        assert_eq!(PathDigest::of_narinfo("garbage"), None);
    }

    /// The default posture: a path present at startup is NOT captured. This
    /// is what stops the first pass on a real machine from trying to mirror
    /// 53,000 paths.
    #[test]
    fn baseline_paths_are_not_captured() {
        let plan = plan_capture(&v(&["a", "b"]), &set(&[]), &set(&[]), &set(&["a", "b"]), &set(&[]), 100);
        assert!(plan.to_capture.is_empty());
        assert_eq!(plan.deferred, 0);
    }

    /// The whole point: something realized after startup gets captured.
    #[test]
    fn a_newly_realized_path_is_captured() {
        let plan = plan_capture(&v(&["a", "b", "new"]), &set(&[]), &set(&[]), &set(&["a", "b"]), &set(&[]), 100);
        assert_eq!(plan.to_capture, v(&["new"]));
    }

    /// Already-cached paths are never re-pushed — this is what makes the
    /// watcher cheap to run on a short interval.
    #[test]
    fn cached_paths_are_skipped() {
        let plan = plan_capture(&v(&["a", "new"]), &set(&["new"]), &set(&[]), &set(&["a"]), &set(&[]), 100);
        assert!(plan.to_capture.is_empty());
    }

    /// A failed push leaves the path uncached, so the next pass retries it
    /// with no retry bookkeeping at all. Modelled here as: still valid, still
    /// not cached, still not in baseline => still a candidate.
    #[test]
    fn a_failed_capture_is_retried_next_pass() {
        let baseline = set(&["a"]);
        let first = plan_capture(&v(&["a", "new"]), &set(&[]), &set(&[]), &baseline, &set(&[]), 100);
        assert_eq!(first.to_capture, v(&["new"]));
        // push failed => cache still empty
        let second = plan_capture(&v(&["a", "new"]), &set(&[]), &set(&[]), &baseline, &set(&[]), 100);
        assert_eq!(second.to_capture, v(&["new"]), "must retry, not drop");
    }

    /// A big build must not turn one tick into an unbounded upload, and the
    /// overflow must be REPORTED rather than silently dropped.
    #[test]
    fn max_per_pass_bounds_the_work_and_reports_the_remainder() {
        let plan = plan_capture(&v(&["a", "b", "c", "d", "e"]), &set(&[]), &set(&[]), &set(&[]), &set(&[]), 2);
        assert_eq!(plan.to_capture.len(), 2);
        assert_eq!(plan.deferred, 3);
    }

    /// An empty baseline is the `--initial-reconcile` mode: everything
    /// missing becomes a candidate.
    #[test]
    fn empty_baseline_backfills() {
        let plan = plan_capture(&v(&["a", "b"]), &set(&["a"]), &set(&[]), &set(&[]), &set(&[]), 100);
        assert_eq!(plan.to_capture, v(&["b"]));
    }

    /// Deterministic order — a bounded pass over unchanged state must pick
    /// the same paths every time, not whatever the hash map yielded.
    #[test]
    fn selection_is_deterministic() {
        let valid = v(&["z", "m", "a", "q"]);
        let a = plan_capture(&valid, &set(&[]), &set(&[]), &set(&[]), &set(&[]), 2);
        let b = plan_capture(&valid, &set(&[]), &set(&[]), &set(&[]), &set(&[]), 2);
        assert_eq!(a, b);
        assert_eq!(a.to_capture, v(&["a", "m"]));
    }

    #[test]
    fn a_refused_path_yields_its_slot_until_its_record_changes() {
        let refused_record = PathDigest::new(H, []);
        let mut refused = Refused::default();
        refused.record("a", refused_record);
        refused.settle("a", Some(refused_record));
        let held: HashSet<String> = refused.keys().cloned().collect();
        let plan = plan_capture(&v(&["a", "b", "c"]), &set(&[]), &set(&[]), &set(&[]), &held, 1);
        assert_eq!(plan.to_capture, v(&["b"]));
        assert_eq!(plan.deferred, 1);

        let std_path = format!("/nix/store/{STD}-rust-std");
        refused.settle("a", Some(PathDigest::new(H, [std_path.as_str()])));
        assert!(refused.is_empty(), "a changed record is tried again");
        let plan = plan_capture(&v(&["a", "b", "c"]), &set(&[]), &set(&[]), &set(&[]), &set(&[]), 1);
        assert_eq!(plan.to_capture, v(&["a"]));
    }

    fn storage() -> (tempfile::TempDir, crate::LocalStorage) {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::LocalStorage::new(dir.path());
        (dir, storage)
    }

    fn planned(plan: &PassPlan) -> Vec<String> {
        plan.to_capture.iter().map(|(_, p)| p.rsplit('-').next().unwrap().to_string()).collect()
    }

    #[tokio::test]
    async fn derivations_are_not_captured_unless_configured() {
        let (_d, storage) = storage();
        let local = fixture::MemPaths::new(&["x", "x.drv"]);
        let mut off = Watcher::start(&local, true, 10, &crate::config::WatchConfig::default()).await.unwrap();
        assert_eq!(planned(&off.plan(&local, &storage).await.unwrap()), ["x"]);
        let on = crate::config::WatchConfig { capture_derivations: true, ..Default::default() };
        let mut on = Watcher::start(&local, true, 10, &on).await.unwrap();
        assert_eq!(planned(&on.plan(&local, &storage).await.unwrap()), ["x", "x.drv"]);
    }

    #[tokio::test]
    async fn a_refused_path_is_not_planned_again_and_is_forgotten_when_it_leaves_the_store() {
        let (_d, storage) = storage();
        let local = fixture::MemPaths::new(&["a", "b"]);
        let mut w = Watcher::start(&local, true, 1, &crate::config::WatchConfig::default()).await.unwrap();
        let first = w.plan(&local, &storage).await.unwrap();
        assert_eq!(planned(&first), ["a"]);
        w.refused(&first.to_capture[0].0, PathDigest::new(fixture::NAR, []));
        let second = w.plan(&local, &storage).await.unwrap();
        assert_eq!(planned(&second), ["b"], "the refused path yields its slot");
        assert_eq!(second.held, 1);
        local.show(1, 2);
        let third = w.plan(&local, &storage).await.unwrap();
        assert_eq!(third.held, 0, "a refusal for a path gone from the store is dropped");
        assert_eq!(w.retained().held, 0);
    }

    #[tokio::test]
    async fn the_held_set_is_capped_oldest_first() {
        let (_d, storage) = storage();
        let local = fixture::MemPaths::new(&["a", "b", "c"]);
        let config = crate::config::WatchConfig { max_held: 2, ..Default::default() };
        let mut w = Watcher::start(&local, true, 10, &config).await.unwrap();
        for (h, _) in w.plan(&local, &storage).await.unwrap().to_capture {
            w.refused(&h, PathDigest::new(fixture::NAR, []));
        }
        assert_eq!(w.retained().held, 2);
        assert_eq!(planned(&w.plan(&local, &storage).await.unwrap()), ["a"], "the oldest refusal is tried again");
    }

    #[tokio::test]
    async fn the_default_posture_captures_only_what_appears_after_start() {
        let (_d, storage) = storage();
        let local = fixture::MemPaths::new(&["a", "b", "c", "d"]);
        local.show(0, 2);
        let mut w = Watcher::start(&local, false, 10, &crate::config::WatchConfig::default()).await.unwrap();
        assert!(w.plan(&local, &storage).await.unwrap().to_capture.is_empty());
        local.show(0, 4);
        let plan = w.plan(&local, &storage).await.unwrap();
        assert_eq!(planned(&plan), ["c", "d"]);
        assert_eq!(plan.scanned, 2, "the scan starts at the startup high-water mark");
    }

    #[tokio::test]
    async fn a_published_entry_whose_record_changed_is_planned_as_stale() {
        use crate::StorageBackend as _;
        let (_d, storage) = storage();
        let local = fixture::MemPaths::new(&["a"]);
        let h = fixture::hash(0);
        storage.put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture(&h, "x")).await.unwrap();
        let mut w = Watcher::start(&local, false, 10, &crate::config::WatchConfig::default()).await.unwrap();
        w.captured(&h, PathDigest::new(H, [format!("/nix/store/{STD}-x").as_str()]));
        let plan = w.plan(&local, &storage).await.unwrap();
        assert_eq!(plan.stale, set(&[&h]));
        assert_eq!(planned(&plan), ["a"]);
    }
}
