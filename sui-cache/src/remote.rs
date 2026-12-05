#![allow(clippy::missing_errors_doc)]

use crate::push::{NarCodec, PushResult, push_path};
use crate::signing::CacheSigner;
use crate::{CacheError, LocalStorage, StorageBackend};

#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("cache url {0:?} is not an http(s) url")]
    BaseUrl(String),
    #[error("{method} {url}: {source}")]
    Transport {
        method: &'static str,
        url: String,
        source: reqwest::Error,
    },
    #[error("{method} {url}: HTTP {status}")]
    Status {
        method: &'static str,
        url: String,
        status: u16,
    },
    #[error("staging {hash}: {source}")]
    Stage { hash: String, source: CacheError },
    #[error("staging {hash}: the staged narinfo or its NAR is missing")]
    Staged { hash: String },
}

#[derive(Debug, Clone)]
pub enum RemoteOutcome {
    Present,
    Pushed(PushResult),
}

#[derive(Debug, Clone)]
pub struct RemoteCache {
    client: reqwest::Client,
    base: String,
}

impl RemoteCache {
    pub fn new(base_url: &str) -> Result<Self, RemoteError> {
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(RemoteError::BaseUrl(base_url.to_string()));
        }
        Ok(Self {
            client: reqwest::Client::new(),
            base: base_url.trim_end_matches('/').to_string(),
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub async fn has_narinfo(&self, hash: &str) -> Result<bool, RemoteError> {
        let url = format!("{}/{hash}.narinfo", self.base);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|source| RemoteError::Transport {
                method: "GET",
                url: url.clone(),
                source,
            })?;
        match resp.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            status => Err(RemoteError::Status {
                method: "GET",
                url,
                status,
            }),
        }
    }

    pub async fn presence(
        &self,
        hashes: Vec<String>,
        concurrency: std::num::NonZeroUsize,
    ) -> std::collections::HashMap<String, Result<bool, RemoteError>> {
        use futures::StreamExt;
        futures::stream::iter(hashes)
            .map(|hash| async move {
                let answer = self.has_narinfo(&hash).await;
                (hash, answer)
            })
            .buffer_unordered(concurrency.get())
            .collect()
            .await
    }

    pub async fn put_nar(&self, nar_url: &str, data: Vec<u8>) -> Result<(), RemoteError> {
        self.put(format!("{}/{nar_url}", self.base), data).await
    }

    pub async fn put_narinfo(&self, hash: &str, narinfo: &str) -> Result<(), RemoteError> {
        self.put(
            format!("{}/{hash}.narinfo", self.base),
            narinfo.as_bytes().to_vec(),
        )
        .await
    }

    async fn put(&self, url: String, body: Vec<u8>) -> Result<(), RemoteError> {
        let resp = self
            .client
            .put(&url)
            .body(body)
            .send()
            .await
            .map_err(|source| RemoteError::Transport {
                method: "PUT",
                url: url.clone(),
                source,
            })?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(RemoteError::Status {
                method: "PUT",
                url,
                status: resp.status().as_u16(),
            })
        }
    }
}

pub async fn push_path_remote(
    remote: &RemoteCache,
    signer: &CacheSigner,
    store_path: &str,
    hash: &str,
    references: &[String],
    deriver: Option<&str>,
    codec: NarCodec,
    universe: &dyn sui_castore::RefUniverse,
    provenance: Option<&sui_compat::narinfo::Provenance>,
) -> Result<RemoteOutcome, RemoteError> {
    if remote.has_narinfo(hash).await? {
        return Ok(RemoteOutcome::Present);
    }
    upload_path_remote(
        remote, signer, store_path, hash, references, deriver, codec, universe, provenance,
    )
    .await
    .map(RemoteOutcome::Pushed)
}

pub async fn upload_path_remote(
    remote: &RemoteCache,
    signer: &CacheSigner,
    store_path: &str,
    hash: &str,
    references: &[String],
    deriver: Option<&str>,
    codec: NarCodec,
    universe: &dyn sui_castore::RefUniverse,
    provenance: Option<&sui_compat::narinfo::Provenance>,
) -> Result<PushResult, RemoteError> {
    let stage_err = |source: CacheError| RemoteError::Stage {
        hash: hash.to_string(),
        source,
    };
    let staged = || RemoteError::Staged {
        hash: hash.to_string(),
    };

    let stage = tempfile::tempdir().map_err(|e| stage_err(CacheError::Io(e)))?;
    let storage = LocalStorage::new(stage.path());
    let result = push_path(
        &storage, signer, store_path, hash, references, deriver, codec, universe, provenance,
    )
    .await
    .map_err(stage_err)?;

    let narinfo = storage
        .get_narinfo(hash)
        .await
        .map_err(stage_err)?
        .ok_or_else(staged)?;
    let nar_url = crate::advertised_url_line(&narinfo)
        .ok_or_else(staged)?
        .to_string();
    let nar = storage
        .get_nar(&nar_url)
        .await
        .map_err(stage_err)?
        .ok_or_else(staged)?;

    remote.put_nar(&nar_url, nar).await?;
    remote.put_narinfo(hash, &narinfo).await?;
    stage.close().map_err(|e| stage_err(CacheError::Io(e)))?;

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CacheConfig;
    use crate::server::{AppState, build_router};
    use std::sync::Arc;
    use sui_compat::narinfo::NarInfo;

    async fn spawn_origin(
        dir: &std::path::Path,
        upload_keys: Vec<String>,
        origin: Arc<CacheSigner>,
    ) -> String {
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir));
        let app = build_router(AppState {
            storage,
            config: CacheConfig {
                upload_keys,
                ..CacheConfig::default()
            },
            signer: Some(origin),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/")
    }

    fn fake_store_path(root: &std::path::Path) -> String {
        let path = root.join("rmt0-hello");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("greeting"), b"hello").unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn remote_push_round_trips_through_a_gated_origin() {
        let cache_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let origin = Arc::new(CacheSigner::generate("origin-1".to_string()));
        let url = spawn_origin(
            cache_dir.path(),
            vec![uploader.public_key_string()],
            origin.clone(),
        )
        .await;
        let remote = RemoteCache::new(&url).unwrap();
        let store_path = fake_store_path(store_dir.path());

        assert!(!remote.has_narinfo("rmt0").await.unwrap());
        let first = push_path_remote(
            &remote,
            &uploader,
            &store_path,
            "rmt0",
            &[],
            None,
            NarCodec::default(),
            &std::collections::BTreeSet::<String>::new(),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(first, RemoteOutcome::Pushed(_)));
        assert!(remote.has_narinfo("rmt0").await.unwrap());

        let second = push_path_remote(
            &remote,
            &uploader,
            &store_path,
            "rmt0",
            &[],
            None,
            NarCodec::default(),
            &std::collections::BTreeSet::<String>::new(),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(second, RemoteOutcome::Present));

        let client = reqwest::Client::new();
        let text = client
            .get(format!("{}/rmt0.narinfo", remote.base_url()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let info = NarInfo::parse(&text).unwrap();
        assert!(crate::signing::narinfo_signed_by_any(
            &info,
            &[uploader.public_key_string()]
        ));
        assert!(crate::signing::narinfo_signed_by_any(
            &info,
            &[origin.public_key_string()]
        ));
        let nar = client
            .get(format!("{}/{}", remote.base_url(), info.url))
            .send()
            .await
            .unwrap();
        assert_eq!(nar.status().as_u16(), 200);
        assert_eq!(nar.bytes().await.unwrap().len() as u64, info.file_size);
    }

    /// The remote mode of the cid receipt: a path whose bytes name a store
    /// path the local store holds, pushed with no references, is refused
    /// before anything is uploaded, so the origin never sees it.
    #[tokio::test]
    async fn remote_push_of_a_path_that_omits_a_named_reference_uploads_nothing() {
        let cache_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let origin = Arc::new(CacheSigner::generate("origin-1".to_string()));
        let url = spawn_origin(cache_dir.path(), vec![], origin).await;
        let remote = RemoteCache::new(&url).unwrap();
        let dep = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
        let path = store_dir.path().join("rmt1-toolchain");
        std::fs::create_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(format!("/nix/store/{dep}-rust-std/lib"), path.join("lib")).unwrap();
        let universe: std::collections::BTreeSet<String> = [dep.to_string()].into_iter().collect();
        let signer = CacheSigner::generate("ci-1".to_string());

        let err = push_path_remote(
            &remote, &signer, path.to_str().unwrap(), "rmt1", &[], None, NarCodec::default(), &universe,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, RemoteError::Stage { source: CacheError::Refused(sui_castore::Refusal::OmittedReferences { .. }), .. }),
            "{err}"
        );
        assert!(!remote.has_narinfo("rmt1").await.unwrap());
        assert!(std::fs::read_dir(cache_dir.path()).map(|d| d.count()).unwrap_or(0) == 0, "nothing reached the origin");
    }

    #[tokio::test]
    async fn remote_push_signed_by_a_non_upload_key_is_refused() {
        let cache_dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let stranger = CacheSigner::generate("ci-1".to_string());
        let origin = Arc::new(CacheSigner::generate("origin-1".to_string()));
        let url = spawn_origin(cache_dir.path(), vec![uploader.public_key_string()], origin).await;
        let remote = RemoteCache::new(&url).unwrap();
        let store_path = fake_store_path(store_dir.path());

        let err = push_path_remote(
            &remote,
            &stranger,
            &store_path,
            "rmt0",
            &[],
            None,
            NarCodec::default(),
            &std::collections::BTreeSet::<String>::new(),
            None,
        )
        .await
        .expect_err("a non-upload key must be refused");
        assert!(
            matches!(err, RemoteError::Status { status: 403, .. }),
            "{err}"
        );
        assert!(!remote.has_narinfo("rmt0").await.unwrap());
    }

    #[derive(Default)]
    struct Probe {
        in_flight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
        served: std::sync::atomic::AtomicUsize,
    }

    async fn spawn_probe(delay: std::time::Duration) -> (String, Arc<Probe>) {
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use std::sync::atomic::Ordering;
        let probe = Arc::new(Probe::default());
        let app = axum::Router::new()
            .route(
                "/{file}",
                axum::routing::get(
                    move |State(p): State<Arc<Probe>>, Path(file): Path<String>| async move {
                        let now = p.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        p.peak.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(delay).await;
                        p.in_flight.fetch_sub(1, Ordering::SeqCst);
                        p.served.fetch_add(1, Ordering::SeqCst);
                        let hash = file.trim_end_matches(".narinfo");
                        if hash.starts_with("have") {
                            StatusCode::OK
                        } else if hash.starts_with("fault") {
                            StatusCode::INTERNAL_SERVER_ERROR
                        } else if hash.starts_with("busy") {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::NOT_FOUND
                        }
                    },
                ),
            )
            .with_state(probe.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), probe)
    }

    fn width(n: usize) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::new(n).unwrap()
    }

    #[tokio::test]
    async fn presence_checks_run_concurrently_up_to_the_configured_bound() {
        let (url, probe) = spawn_probe(std::time::Duration::from_millis(100)).await;
        let remote = RemoteCache::new(&url).unwrap();
        let hashes: Vec<String> = (0..64)
            .map(|i| if i % 2 == 0 { format!("have{i}") } else { format!("miss{i}") })
            .collect();

        let started = std::time::Instant::now();
        let answers = remote.presence(hashes.clone(), width(16)).await;
        let elapsed = started.elapsed();

        let peak = probe.peak.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(peak, 16, "presence must hold exactly the configured width in flight, held {peak}");
        assert!(elapsed < std::time::Duration::from_millis(1600), "64 checks at 100 ms took {elapsed:?}");
        assert_eq!(answers.len(), 64);
        for h in &hashes {
            let present = *answers[h].as_ref().unwrap();
            assert_eq!(present, h.starts_with("have"), "{h}");
        }
    }

    #[tokio::test]
    async fn presence_with_width_one_is_sequential() {
        let (url, probe) = spawn_probe(std::time::Duration::from_millis(5)).await;
        let remote = RemoteCache::new(&url).unwrap();
        let hashes: Vec<String> = (0..8).map(|i| format!("miss{i}")).collect();
        let answers = remote.presence(hashes, width(1)).await;
        assert_eq!(answers.len(), 8);
        assert_eq!(probe.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn presence_on_no_hashes_asks_nothing() {
        let (url, probe) = spawn_probe(std::time::Duration::ZERO).await;
        let remote = RemoteCache::new(&url).unwrap();
        assert!(remote.presence(Vec::new(), width(32)).await.is_empty());
        assert_eq!(probe.served.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_error_response_is_an_error_never_present_or_absent() {
        let (url, _probe) = spawn_probe(std::time::Duration::ZERO).await;
        let remote = RemoteCache::new(&url).unwrap();
        let answers = remote
            .presence(vec!["fault0".into(), "busy0".into(), "have0".into(), "miss0".into()], width(4))
            .await;
        assert!(matches!(answers["fault0"], Err(RemoteError::Status { status: 500, .. })), "{:?}", answers["fault0"]);
        assert!(matches!(answers["busy0"], Err(RemoteError::Status { status: 503, .. })), "{:?}", answers["busy0"]);
        assert!(matches!(answers["have0"], Ok(true)));
        assert!(matches!(answers["miss0"], Ok(false)));
    }

    #[tokio::test]
    async fn an_unreachable_cache_is_an_error_never_present() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let remote = RemoteCache::new(&format!("http://{addr}")).unwrap();
        let answers = remote.presence(vec!["have0".into()], width(4)).await;
        assert!(matches!(answers["have0"], Err(RemoteError::Transport { .. })), "{:?}", answers["have0"]);
    }

    #[tokio::test]
    async fn a_push_against_an_erroring_cache_fails_rather_than_reporting_present() {
        let (url, _probe) = spawn_probe(std::time::Duration::ZERO).await;
        let remote = RemoteCache::new(&url).unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store_path = fake_store_path(store_dir.path());
        let err = push_path_remote(
            &remote,
            &CacheSigner::generate("ci-1".to_string()),
            &store_path,
            "fault1",
            &[],
            None,
            NarCodec::default(),
            &std::collections::BTreeSet::<String>::new(),
            None,
        )
        .await
        .expect_err("a 500 on the presence check must fail the push");
        assert!(matches!(err, RemoteError::Status { status: 500, .. }), "{err}");
    }

    #[test]
    fn a_non_http_cache_url_is_refused() {
        assert!(matches!(
            RemoteCache::new("file:///var/cache/sui"),
            Err(RemoteError::BaseUrl(_))
        ));
    }
}
