//! Axum HTTP server implementing the Nix binary cache protocol.
//!
//! Endpoints:
//! - `GET /nix-cache-info` — cache metadata
//! - `GET /{hash}.narinfo` — narinfo metadata
//! - `PUT /{hash}.narinfo` — upload narinfo
//! - `GET /nar/{path}` — download NAR blob
//! - `PUT /nar/{path}` — upload NAR blob

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;

use crate::StorageBackend;
use crate::config::CacheConfig;
use crate::signing::CacheSigner;
use sui_compat::narinfo::NarInfo;

/// Shared application state for all handlers.
#[derive(Clone)]
pub struct AppState {
    /// The storage backend.
    pub storage: Arc<dyn StorageBackend>,
    /// Cache configuration.
    pub config: CacheConfig,
    /// The ed25519 signer, loaded from `config.signing_key` at startup.
    ///
    /// When present, every narinfo is signed at ingest (`put_narinfo`) so
    /// the durable tier carries a `Sig:` field and every serving tier
    /// inherits it — the signature is content-addressed with the store path
    /// (the fingerprint is over the path), so it deduplicates for free. When
    /// `None`, the cache serves narinfo bytes verbatim (the legacy
    /// pass-through, fail-open behavior).
    pub signer: Option<Arc<CacheSigner>>,
}

/// Build the axum router for the binary cache server.
#[must_use]
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/nix-cache-info", get(cache_info))
        .route("/{hash_narinfo}", get(get_narinfo).put(put_narinfo))
        .route("/nar/{*path}", get(get_nar).put(put_nar))
        // Real Nix NARs routinely exceed axum's default 2 MiB body limit
        // (Go binaries, dockerTools image layers). Disable it so
        // `nix copy --to http://<sui>` write-through stores large NARs
        // instead of returning HTTP 413. (Closes ground-truth Gap B.)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

/// Start the cache server and listen for connections.
///
/// # Errors
///
/// Returns an error if binding or serving fails.
pub async fn serve(
    config: CacheConfig,
    storage: Arc<dyn StorageBackend>,
) -> Result<(), crate::CacheError> {
    let listen = config.listen.clone();

    for key in &config.upload_keys {
        crate::signing::parse_public_key(key)
            .map_err(|e| crate::CacheError::Signing(format!("upload key {key:?}: {e}")))?;
    }

    // Load the ed25519 signing key (if configured) at startup. The key is
    // sourced from a file path — in production that path is a cofre/ESO-
    // materialized Kubernetes Secret mount, never a plaintext literal. When
    // no key is configured the daemon serves unsigned (the legacy behavior);
    // a warning is logged so the fail-open posture is never silent.
    let signer = match &config.signing_key {
        Some(path) => {
            let key_str = std::fs::read_to_string(path).map_err(crate::CacheError::Io)?;
            let signer = CacheSigner::from_secret_key_string(key_str.trim())?;
            tracing::info!(
                key_name = signer.key_name(),
                public_key = %signer.public_key_string(),
                "sui-cache signing ENABLED — every ingested narinfo is signed; \
                 distribute the public key to consumers as a trusted-public-key",
            );
            Some(Arc::new(signer))
        }
        None => {
            tracing::warn!(
                "sui-cache signing DISABLED (no signing_key configured) — narinfo \
                 served unsigned; consumers cannot verify integrity. Set a \
                 cofre/ESO-backed signing key to close the poisoned-write hole.",
            );
            None
        }
    };

    if config.upload_keys.is_empty() {
        if signer.is_some() && config.sign_unauthenticated_uploads {
            tracing::warn!(
                "sui-cache uploads are UNAUTHENTICATED (no upload_keys configured) and \
                 sign_unauthenticated_uploads is on: any peer that can reach PUT can publish a \
                 path the origin vouches for. Pass --upload-key to gate writes.",
            );
        } else if signer.is_some() {
            tracing::warn!(
                "sui-cache uploads are UNAUTHENTICATED (no upload_keys configured): uploaded \
                 narinfos are stored unsigned; pass --upload-key to gate and sign them",
            );
        }
    } else {
        tracing::info!(
            upload_keys = config.upload_keys.len(),
            "sui-cache uploads GATED: a narinfo is accepted only when signed by an upload key; \
             NAR blobs are write-once",
        );
    }

    let state = AppState {
        storage,
        config,
        signer,
    };
    let app = build_router(state);

    tracing::info!("sui-cache listening on {listen}");
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(crate::CacheError::Io)?;
    axum::serve(listener, app)
        .await
        .map_err(crate::CacheError::Io)?;
    Ok(())
}

/// Sign an admitted narinfo at ingest.
///
/// Idempotent: if the narinfo already carries a signature under this
/// signer's key name, it is returned unchanged (so a re-`put` of an
/// already-signed path does not double-sign). Otherwise the signer's
/// `keyname:base64sig` is appended. Only `Sig:` lines change, which is what
/// keeps the value admitted.
fn sign_admitted(signer: &CacheSigner, admitted: &sui_castore::AdmittedNarInfo) -> sui_castore::AdmittedNarInfo {
    let key_prefix = format!("{}:", signer.key_name());
    let info = admitted.info();
    if info.signatures.iter().any(|s| s.starts_with(&key_prefix)) {
        return admitted.clone();
    }
    let mut signatures = info.signatures.clone();
    signatures.push(signer.sign_narinfo(info));
    admitted.with_signatures(signatures)
}

/// `GET /nix-cache-info` — returns cache metadata.
async fn cache_info(State(state): State<AppState>) -> impl IntoResponse {
    let body = format!(
        "StoreDir: {}\nWantMassQuery: {}\nPriority: {}\n",
        state.config.store_dir,
        if state.config.want_mass_query { 1 } else { 0 },
        state.config.priority,
    );
    (
        StatusCode::OK,
        [("content-type", "text/x-nix-cache-info")],
        body,
    )
}

/// `GET /{hash}.narinfo` — returns narinfo text.
async fn get_narinfo(
    State(state): State<AppState>,
    Path(hash_narinfo): Path<String>,
) -> impl IntoResponse {
    let Some(hash) = hash_narinfo.strip_suffix(".narinfo") else {
        return StatusCode::NOT_FOUND.into_response();
    };

    match state.storage.get_narinfo(hash).await {
        // A STORED-BUT-UNUSABLE narinfo is served as a MISS, never as a hit.
        //
        // Measured on one production cluster, 2026-08: two rows in the durable tier held a
        // zero-length value, and this arm happily returned them as
        // `200 text/x-nix-narinfo` with an empty body. Nix parses that as a
        // narinfo, finds no `StorePath:`, and fails the whole operation:
        //
        //     error: NAR info file 'kkknnnlv5xplv4ilsfskdvccmvi4ia7i.narinfo'
        //            is corrupt: StorePath missing
        //
        // Two poisoned rows out of 6898 were enough to abort EVERY
        // `nix copy --to` against this cache, because the client hits the bad
        // entry while querying which paths the destination already has.
        //
        // That is strictly worse than not having the entry at all, and it is the
        // same argument the `Err` arm below already makes: a 404 is a miss and
        // the build proceeds; anything else converts a cold accelerator into a
        // hard dependency. An unusable hit is a miss that lies, so it is
        // classified with the misses.
        // The serve-time half of admission: an entry that does not parse, names
        // another store path than its key, or advertises an unaddressable URL
        // or an undecodable codec is a miss too (`sui cache audit` checks the
        // bytes).
        Ok(Some(content)) if !sui_castore::is_servable_under(hash, &content) => {
            tracing::error!(
                hash = %hash,
                len = content.len(),
                "get_narinfo: stored narinfo is unusable (empty, unparseable, or not this key's) — \
                 SERVING 404 so the client treats it as a miss instead of aborting; this entry is \
                 poison and should be evicted (`sui cache audit --evict`)",
            );
            StatusCode::NOT_FOUND.into_response()
        }
        Ok(Some(content)) => (
            StatusCode::OK,
            [("content-type", "text/x-nix-narinfo")],
            content,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        // A cache read is DEFINITIONALLY optional: if the storage cannot answer,
        // the honest answer to the client is "I don't have it" (404), never
        // "something is broken" (500). Nix treats a 404 as a cache miss and
        // builds; it treats a 500 as fatal, retries, and aborts the build. So a
        // 500 here converts a cold accelerator into a hard dependency and takes
        // down every consuming pipeline — which is exactly what it did.
        //
        // Loud at ERROR so the degradation is never silent: the request
        // survives, the fault stays visible.
        Err(e) => {
            tracing::error!(
                hash = %hash,
                error = %e,
                "get_narinfo: storage backend failed — DEGRADING TO CACHE MISS (404) so the \
                 client rebuilds instead of aborting; the backend needs attention",
            );
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// `PUT /{hash}.narinfo` — uploads narinfo text.
async fn put_narinfo(
    State(state): State<AppState>,
    Path(hash_narinfo): Path<String>,
    body: Bytes,
) -> impl IntoResponse {
    let Some(hash) = hash_narinfo.strip_suffix(".narinfo") else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let content = match String::from_utf8(body.to_vec()) {
        Ok(s) => s,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    // REFUSE AT INGEST what can never be served. `StorePath:` is what makes a
    // narinfo a narinfo — nix's own reader fails with "corrupt: StorePath
    // missing" without it — so a body lacking one is a malformed upload, which
    // is the client's fault and belongs with the other 400s above.
    //
    // This is the CAUSE half of the pair; the read path also refuses to serve an
    // unusable entry, because entries predating this check are already in the
    // durable tier and a cache that can be poisoned once will be again. Fixing
    // only the read would leave the tier accumulating garbage; fixing only the
    // write would leave the existing garbage fatal.
    if !crate::is_servable_narinfo(&content) {
        tracing::warn!(
            hash = %hash,
            len = content.len(),
            "put_narinfo: refusing a narinfo with no StorePath line — an entry that cannot be \
             served is worse than an absent one, because nix aborts on it instead of missing",
        );
        return StatusCode::BAD_REQUEST.into_response();
    }

    // A narinfo's `URL:` becomes a storage key, and on the local tier a path
    // joined onto the cache root — so `URL: ../../etc/passwd` has to be refused
    // rather than sanitized at each of those uses. The backend refuses it too,
    // but a refusal there arrives as a 500 (a server fault); a malformed upload
    // is the client's, so it is classified here.
    if let Some(url) = crate::advertised_url_line(&content) {
        if !crate::is_addressable_nar_path(url) {
            tracing::warn!(
                hash = %hash, url = %url,
                "put_narinfo: refusing a narinfo whose URL is not an addressable relative path",
            );
            return StatusCode::BAD_REQUEST.into_response();
        }
    }

    if !state.config.upload_keys.is_empty() && !upload_is_authorized(&state.config, hash, &content)
    {
        tracing::warn!(
            hash = %hash,
            "put_narinfo: refusing a narinfo not signed by any upload key for this path",
        );
        return StatusCode::FORBIDDEN.into_response();
    }

    // ADMISSION — the narinfo must describe the NAR already uploaded at its
    // `URL:` (nix uploads the NAR first), byte for byte, and list every store
    // path that NAR names which this cache holds. A refusal is the uploader's
    // fault (400, reason in the body) and refuses this entry alone.
    let universe = sui_castore::CacheUniverse(state.storage.as_ref());
    let admitted = match sui_castore::admit_stored(state.storage.as_ref(), hash, &content, &universe).await {
        Ok(a) => a,
        Err(sui_castore::AdmissionError::Refused(r)) => {
            tracing::warn!(
                hash = %hash, refusal = r.kind(), reason = %r,
                "put_narinfo: refused at admission — the entry does not match its NAR",
            );
            return (StatusCode::BAD_REQUEST, r.to_string()).into_response();
        }
        Err(sui_castore::AdmissionError::Store(e)) => {
            tracing::error!(
                hash = %hash, error = %e,
                "put_narinfo: admission could not read the store — nothing stored",
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Sign at ingest when a signer is configured, so the durable tier stores
    // the signed narinfo and every serving tier inherits the `Sig:`.
    //
    // Only an authenticated upload is signed (upload keys are configured and
    // the gate above passed), unless the operator turned on signing
    // unauthenticated ones: a signature is a vouch, and an open PUT is anyone.
    let authenticated = !state.config.upload_keys.is_empty();
    let to_store = match &state.signer {
        Some(signer) if authenticated || state.config.sign_unauthenticated_uploads => sign_admitted(signer, &admitted),
        _ => admitted,
    };

    // WRITE-PATH POLICY — deliberately NOT symmetric with the read path.
    //
    // A read has a well-defined "I don't have it" answer in the Nix binary-cache
    // protocol (404), and the client's correct response to it is to build. A
    // write has NO "I did not store it" success answer: returning 200 on a
    // failed write tells the client the path is cached when it is not, so the
    // push pipeline silently does nothing forever and no operator ever learns
    // the cache stopped filling. That is the silent-degradation bug this whole
    // change is against, just pointed the other way.
    //
    // So a failed write stays a 5xx — but the failure it reports is now much
    // rarer and much more honest: `TieredBackend` attempts EVERY durable tier
    // and succeeds if any one accepted the write, so this fires only when
    // nothing was stored anywhere. One broken durable tier (the Postgres-OOM
    // case) no longer fails the push.
    match state.storage.put_narinfo(&to_store).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            tracing::error!(
                hash = %hash,
                error = %e,
                "put_narinfo: EVERY durable tier rejected the write — nothing stored; \
                 reporting failure rather than falsely acknowledging the upload",
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn upload_is_authorized(config: &CacheConfig, hash: &str, content: &str) -> bool {
    let Ok(info) = NarInfo::parse(content) else {
        return false;
    };
    let names_this_hash = info
        .store_path
        .rsplit('/')
        .next()
        .and_then(|base| base.split_once('-'))
        .is_some_and(|(path_hash, _)| path_hash == hash);
    names_this_hash && crate::signing::narinfo_signed_by_any(&info, &config.upload_keys)
}

/// The NAR media type implied by a URL suffix.
fn nar_content_type(path: &str) -> &'static str {
    if path.ends_with(".xz") {
        "application/x-xz"
    } else if path.ends_with(".zstd") || path.ends_with(".zst") {
        "application/zstd"
    } else {
        "application/x-nix-nar"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskedRange {
    From { first: u64, last: Option<u64> },
    Last(u64),
}

impl AskedRange {
    fn within(self, len: u64) -> Option<std::ops::Range<u64>> {
        let part = match self {
            Self::From { first, last } => first..last.map_or(len, |l| l.saturating_add(1).min(len)),
            Self::Last(n) => len.saturating_sub(n)..len,
        };
        (part.start < part.end).then_some(part)
    }
}

fn parse_range(said: &str) -> Option<AskedRange> {
    let (first, last) = said.trim().strip_prefix("bytes=")?.split_once('-')?;
    match (first.trim(), last.trim()) {
        ("", "") => None,
        ("", n) => n.parse().ok().map(AskedRange::Last),
        (f, "") => Some(AskedRange::From { first: f.parse().ok()?, last: None }),
        (f, l) => {
            let (first, last) = (f.parse().ok()?, l.parse().ok()?);
            (first <= last).then_some(AskedRange::From { first, last: Some(last) })
        }
    }
}

fn asked_range(headers: &HeaderMap) -> Option<AskedRange> {
    if headers.contains_key("if-range") {
        return None;
    }
    parse_range(headers.get("range")?.to_str().ok()?)
}

async fn nar_len(storage: &dyn StorageBackend, nar_path: &str) -> Option<u64> {
    for hash in storage.nar_ref_index().referrers(nar_path).await.ok()? {
        if let Ok(Some(text)) = storage.get_narinfo(&hash).await
            && let Ok(info) = NarInfo::parse(&text)
            && info.url == nar_path
            && info.file_size > 0
        {
            return Some(info.file_size);
        }
    }
    None
}

fn cut(stream: sui_castore::NarStream, part: std::ops::Range<u64>) -> sui_castore::NarStream {
    use futures::StreamExt;
    let end = part.end;
    stream
        .scan(0u64, move |at, chunk| {
            let out = match chunk {
                Err(e) => Some(Err(e)),
                Ok(_) if *at >= end => None,
                Ok(bytes) => {
                    let len = bytes.len() as u64;
                    let from = part.start.saturating_sub(*at).min(len);
                    let to = (end - *at).min(len);
                    *at += len;
                    Some(Ok(bytes.slice(from as usize..to.max(from) as usize)))
                }
            };
            futures::future::ready(out)
        })
        .filter(|chunk| futures::future::ready(!matches!(chunk, Ok(b) if b.is_empty())))
        .boxed()
}

/// `GET /nar/{path}` — **streams** a compressed NAR blob, or the one byte
/// range a client asked for, so a download that was cut off goes on.
///
/// A range needs the length of the blob, which the narinfo that advertises it
/// declares. A blob nobody advertises, several ranges in one request, or an
/// `If-Range` gets the whole blob with 200, as RFC 9110 allows.
///
/// The body is wired straight from the backend's chunk stream to the socket, so
/// serving a 2 GiB NAR costs this process one chunk, not 2 GiB. It used to
/// collect the blob into a `Vec<u8>` and hand axum the whole thing.
///
/// The cost of streaming: the status line is committed before the bytes are
/// known-good, so a fault *mid-body* can no longer become a 404. It shows up as
/// a truncated response, which Nix rejects on the NarHash it already has from
/// the narinfo — a loud client-side failure, not a silent bad substitution. A
/// fault *before* the first byte still degrades to a miss exactly as before.
async fn get_nar(
    State(state): State<AppState>,
    Path(path): Path<String>,
    asked: HeaderMap,
) -> impl IntoResponse {
    let nar_path = format!("nar/{path}");
    let span = match asked_range(&asked) {
        Some(range) => nar_len(state.storage.as_ref(), &nar_path)
            .await
            .map(|len| (range.within(len), len)),
        None => None,
    };
    if let Some((None, len)) = span {
        let whole = [("content-range", ["bytes */", &len.to_string()].concat())];
        return (StatusCode::RANGE_NOT_SATISFIABLE, whole).into_response();
    }
    match state.storage.get_nar_stream(&nar_path).await {
        Ok(Some(stream)) => {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", nar_content_type(&path).parse().unwrap());
            headers.insert("accept-ranges", axum::http::HeaderValue::from_static("bytes"));
            match span {
                Some((Some(part), len)) => {
                    let said = ["bytes ", &part.start.to_string(), "-", &(part.end - 1).to_string(), "/", &len.to_string()].concat();
                    headers.insert("content-range", said.parse().unwrap());
                    headers.insert("content-length", (part.end - part.start).into());
                    (StatusCode::PARTIAL_CONTENT, headers, Body::from_stream(cut(stream, part))).into_response()
                }
                _ => (StatusCode::OK, headers, Body::from_stream(stream)).into_response(),
            }
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        // Same rule as `get_narinfo`: an unanswerable read is a miss, not a
        // server error. See that handler for why 500 here is load-bearing-fatal.
        Err(e) => {
            tracing::error!(
                nar_path = %nar_path,
                error = %e,
                "get_nar: storage backend failed — DEGRADING TO CACHE MISS (404) so the \
                 client rebuilds instead of aborting; the backend needs attention",
            );
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// sha256 of a staged upload, read once more in bounded chunks.
async fn sha256_of(src: &dyn sui_castore::NarSource) -> Result<[u8; 32], crate::CacheError> {
    use futures::StreamExt;
    use sha2::Digest;
    let mut stream = src.open().await?;
    let mut sha = sha2::Sha256::new();
    while let Some(chunk) = stream.next().await {
        sha.update(&chunk?);
    }
    Ok(sha.finalize().into())
}

/// `PUT /nar/{path}` — **streams** a compressed NAR blob into storage.
///
/// The request body is spooled in bounded chunks (see
/// [`spool_or_buffer`](sui_castore::spool_or_buffer)) and handed to the backend
/// as a re-openable source. It used to arrive as `body: Bytes` — axum collecting
/// every frame and concatenating them — which put the whole NAR in the heap
/// *before* storage even saw it, on top of whatever each tier then copied.
///
/// The spool directory is `TMPDIR` (via `std::env::temp_dir()`), so an operator
/// points it at a real volume without a code change. If no spool file can be
/// created the ingest falls back to a **capped** in-memory buffer and NARs above
/// the cap are refused — bounded either way, never unbounded.
async fn put_nar(
    State(state): State<AppState>,
    Path(path): Path<String>,
    body: Body,
) -> impl IntoResponse {
    let nar_path = format!("nar/{path}");

    if !state.config.upload_keys.is_empty() {
        match state.storage.get_nar_stream(&nar_path).await {
            Ok(Some(_)) => return StatusCode::OK.into_response(),
            Ok(None) => {}
            Err(e) => {
                tracing::error!(
                    nar_path = %nar_path,
                    error = %e,
                    "put_nar: cannot tell whether the blob exists, and a gated cache never \
                     overwrites one — nothing stored",
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    let src = match sui_castore::spool_or_buffer(
        body.into_data_stream(),
        &std::env::temp_dir(),
        sui_castore::DEFAULT_INGEST_MEMORY_CAP,
    )
    .await
    {
        Ok(src) => src,
        Err(e) => {
            tracing::error!(
                nar_path = %nar_path,
                error = %e,
                "put_nar: could not stage the upload (spool write failed, or it exceeded \
                 the in-memory fallback cap) — nothing stored",
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // A content-keyed name (`nar/<nix32 sha256>.nar…`, the layout cppnix and
    // sui's push write) is a claim about the bytes; an upload that does not
    // hash to its own name is refused, so no name can ever hold two
    // builders' bytes. Other names (the old store-hash layout) pass as before.
    if let Some(want) = sui_castore::nar_content_key(&nar_path) {
        match sha256_of(src.as_ref()).await {
            Ok(got) if got == want => {}
            Ok(got) => {
                let actual = sui_compat::store_path::nix_base32_encode(&got);
                tracing::warn!(
                    nar_path = %nar_path, actual = %actual,
                    "put_nar: refusing bytes that do not hash to their content-keyed name",
                );
                return (
                    StatusCode::BAD_REQUEST,
                    format!("{nar_path} names other bytes; the upload hashes to sha256:{actual}"),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::error!(nar_path = %nar_path, error = %e, "put_nar: could not re-read the staged upload");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }

    // See `put_narinfo` for the write-path policy and why it is deliberately
    // asymmetric with the read path.
    match state.storage.put_nar_stream(&nar_path, src.as_ref()).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            tracing::error!(
                nar_path = %nar_path,
                error = %e,
                "put_nar: EVERY durable tier rejected the write — nothing stored; \
                 reporting failure rather than falsely acknowledging the upload",
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalStorage;
    use crate::config::BackendConfig;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_app(dir: &std::path::Path) -> Router {
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir));
        let config = CacheConfig {
            listen: "127.0.0.1:0".to_string(),
            backend: BackendConfig::Local {
                path: dir.to_path_buf(),
            },
            priority: 40,
            want_mass_query: true,
            store_dir: "/nix/store".to_string(),
            signing_key: None,
            require_sigs: false,
            // Serving never compresses — the push-side codec is irrelevant
            // here, so take whatever the prescribed tier names.
            ..CacheConfig::default()
        };
        build_router(AppState {
            storage,
            config,
            signer: None,
        })
    }

    async fn body_string(response: axum::http::Response<Body>) -> String {
        let body = response.into_body();
        let bytes = body.collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Upload an admissible entry's NAR, as nix does before its narinfo, and
    /// return the narinfo text to PUT.
    async fn upload_nar(app: &Router, e: &sui_castore::storage::admission::fixture::FixtureEntry) -> String {
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/{}", e.url))
            .body(Body::from(e.nar_file.clone()))
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
        e.text.clone()
    }

    fn entry(key: &str, refs: &[&str]) -> sui_castore::storage::admission::fixture::FixtureEntry {
        sui_castore::storage::admission::fixture::entry(key, "pkg", format!("contents of {key}").as_bytes(), refs)
    }

    async fn body_bytes(response: axum::http::Response<Body>) -> Vec<u8> {
        let body = response.into_body();
        body.collect().await.unwrap().to_bytes().to_vec()
    }

    #[tokio::test]
    async fn cache_info_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let req = axum::http::Request::builder()
            .uri("/nix-cache-info")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_string(resp).await;
        assert!(body.contains("StoreDir: /nix/store"));
        assert!(body.contains("WantMassQuery: 1"));
        assert!(body.contains("Priority: 40"));
    }

    #[tokio::test]
    async fn get_narinfo_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let req = axum::http::Request::builder()
            .uri("/abc.narinfo")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn put_then_get_narinfo() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let narinfo = upload_nar(&app, &entry("abc", &[])).await;
        let narinfo = narinfo.as_str();

        // PUT narinfo.
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/abc.narinfo")
            .body(Body::from(narinfo.to_string()))
            .unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // GET narinfo.
        let req = axum::http::Request::builder()
            .uri("/abc.narinfo")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_string(resp).await;
        assert!(body.contains("StorePath: /nix/store/abc-pkg"));
    }

    #[tokio::test]
    async fn get_nar_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let req = axum::http::Request::builder()
            .uri("/nar/abc.nar.xz")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn put_then_get_nar() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let nar_data = b"fake nar blob data";

        // PUT NAR.
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/nar/xyz.nar.xz")
            .body(Body::from(nar_data.to_vec()))
            .unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // GET NAR.
        let req = axum::http::Request::builder()
            .uri("/nar/xyz.nar.xz")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_bytes(resp).await;
        assert_eq!(body, nar_data);
    }

    #[test]
    fn a_range_is_read_as_rfc_9110_writes_it() {
        let within = |said: &str, len| parse_range(said).map(|r| r.within(len));
        assert_eq!(within("bytes=0-0", 10), Some(Some(0..1)));
        assert_eq!(within("bytes=2-4", 10), Some(Some(2..5)));
        assert_eq!(within("bytes=4-", 10), Some(Some(4..10)));
        assert_eq!(within("bytes=4-99", 10), Some(Some(4..10)));
        assert_eq!(within("bytes=-3", 10), Some(Some(7..10)));
        assert_eq!(within("bytes=-99", 10), Some(Some(0..10)));
        assert_eq!(within("bytes=10-", 10), Some(None));
        assert_eq!(within("bytes=-0", 10), Some(None));
        let end = u64::MAX.to_string();
        assert_eq!(within(&["bytes=0-", &end].concat(), 10), Some(Some(0..10)));
        for said in ["", "bytes=", "bytes=-", "bytes=4-2", "bytes=a-b", "bytes=0-1,3-4", "lines=0-1"] {
            assert_eq!(parse_range(said), None, "{said}");
        }
    }

    #[tokio::test]
    async fn a_cut_stream_holds_the_same_bytes_at_every_chunk_size() {
        use futures::{StreamExt, TryStreamExt};
        let all: Vec<u8> = (0..100u8).collect();
        for size in [1, 3, 7, 50, 100, 200] {
            for part in [0..1, 0..100, 6..8, 49..51, 99..100, 13..77] {
                let chunks: Vec<_> =
                    all.chunks(size).map(|c| Ok(bytes::Bytes::copy_from_slice(c))).collect();
                let stream: sui_castore::NarStream = futures::stream::iter(chunks).boxed();
                let got: Vec<bytes::Bytes> = cut(stream, part.clone()).try_collect().await.unwrap();
                assert!(got.iter().all(|c| !c.is_empty()));
                let want = &all[part.start as usize..part.end as usize];
                assert_eq!(got.concat(), want, "{size} {part:?}");
            }
        }
    }

    #[tokio::test]
    async fn one_range_of_an_advertised_nar_is_answered_with_that_range() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let e = entry("00000000000000000000000000000000", &[]);
        let text = upload_nar(&app, &e).await;
        let put = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/{}.narinfo", e.key))
            .body(Body::from(text))
            .unwrap();
        assert_eq!(app.clone().oneshot(put).await.unwrap().status(), StatusCode::OK);
        let get = |url: String, headers: Vec<(&'static str, String)>| {
            let mut req = axum::http::Request::builder().uri(url);
            for (name, value) in headers {
                req = req.header(name, value);
            }
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        let url = format!("/{}", e.url);
        let len = e.nar_file.len();

        let part = get(url.clone(), vec![("range", "bytes=5-14".to_owned())]).await.unwrap();
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.headers()["content-range"], format!("bytes 5-14/{len}"));
        assert_eq!(part.headers()["content-length"], "10");
        assert_eq!(body_bytes(part).await, e.nar_file[5..15]);

        let rest = get(url.clone(), vec![("range", "bytes=5-".to_owned())]).await.unwrap();
        assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body_bytes(rest).await, e.nar_file[5..]);

        let past = get(url.clone(), vec![("range", format!("bytes={len}-"))]).await.unwrap();
        assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(past.headers()["content-range"], format!("bytes */{len}"));

        for headers in [
            vec![],
            vec![("range", "bytes=0-1,3-4".to_owned())],
            vec![("range", "bytes=0-1".to_owned()), ("if-range", "x".to_owned())],
        ] {
            let whole = get(url.clone(), headers).await.unwrap();
            assert_eq!(whole.status(), StatusCode::OK);
            assert_eq!(whole.headers()["accept-ranges"], "bytes");
            assert_eq!(body_bytes(whole).await, e.nar_file);
        }
    }

    #[tokio::test]
    async fn a_range_of_a_nar_nobody_advertises_gets_the_whole_nar() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let e = entry("00000000000000000000000000000000", &[]);
        upload_nar(&app, &e).await;
        let req = axum::http::Request::builder()
            .uri(format!("/{}", e.url))
            .header("range", "bytes=0-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await, e.nar_file);
    }

    /// A zero-length stored narinfo must read as a MISS, not as a 200.
    ///
    /// This is the exact production poison: the durable tier held two
    /// zero-length values and served them as `200` with an empty body, and nix
    /// aborted every `nix copy --to` with "corrupt: StorePath missing". The
    /// entry is written straight through the storage backend, bypassing
    /// `put_narinfo`, precisely because the ingest guard now refuses it —
    /// entries predating that guard still exist and must not be fatal.
    #[tokio::test]
    async fn get_narinfo_serves_a_poisoned_entry_as_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(dir.path());
        storage.put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture("poison", "")).await.unwrap();

        let app = test_app(dir.path());
        let req = axum::http::Request::builder()
            .uri("/poison.narinfo")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "an unusable hit must degrade to a miss; a 200 with an empty body makes the client \
             ABORT rather than build, which is strictly worse than not having the entry"
        );
    }

    /// The ingest half: a narinfo with no StorePath is refused at the door.
    #[tokio::test]
    async fn put_narinfo_refuses_a_body_with_no_store_path() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/empty.narinfo")
            .body(Body::from(""))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "an empty body cannot become a servable narinfo, so it is the client's error"
        );
    }

    /// Control: a well-formed narinfo still round-trips, so the two guards
    /// above cannot be passing by rejecting everything.
    #[tokio::test]
    async fn put_then_get_a_well_formed_narinfo_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let good = upload_nar(&app, &entry("ok", &[])).await;

        let put = axum::http::Request::builder()
            .method("PUT")
            .uri("/ok.narinfo")
            .body(Body::from(good))
            .unwrap();
        let resp = app.clone().oneshot(put).await.unwrap();
        assert!(
            resp.status().is_success(),
            "a valid narinfo must still be accepted"
        );

        let get = axum::http::Request::builder()
            .uri("/ok.narinfo")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(get).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "and must still be served");
    }

    #[tokio::test]
    async fn get_narinfo_content_type() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(dir.path());
        storage
            .put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture("ct", "StorePath: /nix/store/ct-pkg\nURL: nar/ct.nar.xz\nCompression: xz\nFileHash: sha256:a\nFileSize: 1\nNarHash: sha256:b\nNarSize: 2\nReferences: \n"))
            .await
            .unwrap();

        let app = test_app(dir.path());
        let req = axum::http::Request::builder()
            .uri("/ct.narinfo")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "text/x-nix-narinfo"
        );
    }

    #[tokio::test]
    async fn get_nar_xz_content_type() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(dir.path());
        storage.put_nar("nar/test.nar.xz", b"data").await.unwrap();

        let app = test_app(dir.path());
        let req = axum::http::Request::builder()
            .uri("/nar/test.nar.xz")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/x-xz"
        );
    }

    #[tokio::test]
    async fn cache_info_custom_priority() {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let config = CacheConfig {
            priority: 10,
            want_mass_query: false,
            ..CacheConfig::default()
        };
        let app = build_router(AppState {
            storage,
            config,
            signer: None,
        });

        let req = axum::http::Request::builder()
            .uri("/nix-cache-info")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        let body = body_string(resp).await;
        assert!(body.contains("Priority: 10"));
        assert!(body.contains("WantMassQuery: 0"));
    }

    /// Sign-on-ingest proof: with a signer configured, a `PUT`-then-`GET`
    /// narinfo comes back carrying a `Sig:` that verifies against the
    /// signer's public key. This exercises the exact serve-path wiring
    /// (`put_narinfo` → `sign_narinfo_text`), not just the library.
    #[tokio::test]
    async fn put_narinfo_signs_at_ingest_and_get_returns_verifiable_sig() {
        use crate::signing::{CacheSigner, verify_narinfo_signature};

        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let signer = Arc::new(CacheSigner::generate("ingest-key".to_string()));
        let pk = signer.public_key_string();
        let config = CacheConfig {
            listen: "127.0.0.1:0".to_string(),
            backend: BackendConfig::Local {
                path: dir.path().to_path_buf(),
            },
            priority: 40,
            want_mass_query: true,
            store_dir: "/nix/store".to_string(),
            signing_key: None,
            require_sigs: false,
            sign_unauthenticated_uploads: true,
            ..CacheConfig::default()
        };
        let app = build_router(AppState {
            storage,
            config,
            signer: Some(signer.clone()),
        });

        // Unsigned narinfo (references deliberately unsorted).
        let narinfo = upload_nar(&app, &entry("abc", &["zzz-b", "aaa-a"])).await;

        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/abc.narinfo")
            .body(Body::from(narinfo))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = axum::http::Request::builder()
            .uri("/abc.narinfo")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;

        let parsed = NarInfo::parse(&body).unwrap();
        assert_eq!(
            parsed.signatures.len(),
            1,
            "GET must return a signed narinfo"
        );
        assert!(parsed.signatures[0].starts_with("ingest-key:"));
        assert!(
            verify_narinfo_signature(&parsed, &parsed.signatures[0], &pk).unwrap(),
            "the ingest signature must verify against the signer public key",
        );
    }

    /// Re-`PUT` of an already-signed narinfo does not double-sign.
    #[tokio::test]
    async fn put_narinfo_is_idempotent_under_our_key() {
        use crate::signing::CacheSigner;

        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let signer = Arc::new(CacheSigner::generate("dedupe-key".to_string()));
        let config = CacheConfig {
            listen: "127.0.0.1:0".to_string(),
            backend: BackendConfig::Local {
                path: dir.path().to_path_buf(),
            },
            priority: 40,
            want_mass_query: true,
            store_dir: "/nix/store".to_string(),
            signing_key: None,
            require_sigs: false,
            sign_unauthenticated_uploads: true,
            ..CacheConfig::default()
        };
        let app = build_router(AppState {
            storage,
            config,
            signer: Some(signer),
        });

        let narinfo = upload_nar(&app, &entry("def", &[])).await;

        // First PUT (signs), GET the signed text, PUT it back.
        for uri in ["/def.narinfo"] {
            let req = axum::http::Request::builder()
                .method("PUT")
                .uri(uri)
                .body(Body::from(narinfo.clone()))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK
            );
        }
        let req = axum::http::Request::builder()
            .uri("/def.narinfo")
            .body(Body::empty())
            .unwrap();
        let signed = body_string(app.clone().oneshot(req).await.unwrap()).await;

        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/def.narinfo")
            .body(Body::from(signed.clone()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK
        );

        let req = axum::http::Request::builder()
            .uri("/def.narinfo")
            .body(Body::empty())
            .unwrap();
        let final_text = body_string(app.oneshot(req).await.unwrap()).await;
        let parsed = NarInfo::parse(&final_text).unwrap();
        assert_eq!(parsed.signatures.len(), 1, "must not double-sign on re-PUT");
    }

    // ── a broken backend degrades to a MISS, never a 500 (the incident) ────

    /// A backend that is reachable but cannot answer — the exact shape of the
    /// Postgres L2 whose tables were destroyed with its `emptyDir`.
    #[derive(Default)]
    struct BrokenStorage {
        /// Unreachable in practice — every verb above it errors first — but the
        /// trait requires a decision, and "an empty index" is the honest one for
        /// a backend that stores nothing.
        nar_refs: crate::MemNarRefIndex,
    }

    #[async_trait::async_trait]
    impl StorageBackend for BrokenStorage {
        async fn get_narinfo(&self, _hash: &str) -> Result<Option<String>, crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: error returned from database: relation \"sui_cache_narinfo\" does not exist",
            )))
        }
        async fn put_narinfo_record(
            &self,
            _hash: &str,
            _content: &str,
            _write: crate::RecordWrite,
        ) -> Result<(), crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: down",
            )))
        }
        async fn delete_narinfo_record(&self, _hash: &str) -> Result<(), crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: down",
            )))
        }
        async fn delete_nar_record(&self, _nar_path: &str) -> Result<(), crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: down",
            )))
        }
        fn nar_ref_index(&self) -> &dyn crate::NarRefIndex {
            &self.nar_refs
        }
        async fn get_nar(&self, _path: &str) -> Result<Option<Vec<u8>>, crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: error returned from database: relation \"sui_cache_nar\" does not exist",
            )))
        }
        async fn put_nar(&self, _path: &str, _data: &[u8]) -> Result<(), crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: down",
            )))
        }
        /// An in-memory test double holds whole values by construction. The
        /// declaration is required precisely so a *production* backend cannot
        /// inherit this path by omission.
        fn nar_residency(&self) -> crate::NarResidency {
            crate::NarResidency::WholeValue
        }

        async fn list_narinfos(&self) -> Result<Vec<String>, crate::CacheError> {
            Err(crate::CacheError::Io(std::io::Error::other(
                "postgres: down",
            )))
        }
    }

    fn broken_app() -> Router {
        let storage: Arc<dyn StorageBackend> = Arc::new(BrokenStorage::default());
        build_router(AppState {
            storage,
            config: CacheConfig::default(),
            signer: None,
        })
    }

    #[tokio::test]
    async fn broken_backend_narinfo_read_is_a_miss_not_a_server_error() {
        // THE defect. nix treats 404 as a cache miss and builds; it treats 500
        // as fatal, retries 5x, and aborts the build ~35s in before compiling
        // anything. An optional accelerator must never be able to do that.
        let resp = broken_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/abc.narinfo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "a backend that cannot answer must report a MISS, never a 500",
        );
        assert_ne!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn broken_backend_nar_read_is_a_miss_not_a_server_error() {
        let resp = broken_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/nar/abc.nar.xz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cache_info_still_answers_while_the_backend_is_broken() {
        // The cache must still advertise itself, so nix's substituter probe
        // succeeds and the miss path is exercised normally.
        let resp = broken_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/nix-cache-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_totally_failed_write_still_reports_failure() {
        // The deliberate asymmetry: there is no "I did not store it" success
        // answer in the protocol, so acknowledging a write that landed nowhere
        // would silently stop the cache from ever filling. Writes stay honest.
        let narinfo = "StorePath: /nix/store/abc-hello\nURL: nar/abc.nar.xz\nCompression: xz\nFileHash: sha256:a\nFileSize: 1\nNarHash: sha256:b\nNarSize: 2\nReferences: \n";
        let resp = broken_app()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/abc.narinfo")
                    .body(Body::from(narinfo))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A `URL:` that escapes the cache root is a **client** error (400), not a
    /// server fault (500), and nothing is stored.
    ///
    /// The `URL:` becomes a storage key and, on the local tier, a path joined
    /// onto the cache root — the one narinfo field that is used as a filesystem
    /// path, so it is validated at the request boundary.
    #[tokio::test]
    async fn put_narinfo_with_a_traversal_url_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let evil = "StorePath: /nix/store/abc-hello\nURL: ../../escape.nar\nCompression: xz\n\
                    FileHash: sha256:a\nFileSize: 1\nNarHash: sha256:b\nNarSize: 2\nReferences: \n";

        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/abc.narinfo")
            .body(Body::from(evil))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let get = axum::http::Request::builder()
            .uri("/abc.narinfo")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(get).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "a rejected narinfo must not have been stored",
        );
    }

    fn gated_app(
        dir: &std::path::Path,
        upload_keys: Vec<String>,
        signer: Option<Arc<CacheSigner>>,
    ) -> Router {
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir));
        build_router(AppState {
            storage,
            config: CacheConfig {
                upload_keys,
                ..CacheConfig::default()
            },
            signer,
        })
    }

    fn gate_entry() -> sui_castore::storage::admission::fixture::FixtureEntry {
        entry("gate", &[])
    }

    fn gate_narinfo() -> NarInfo {
        NarInfo::parse(&gate_entry().text).unwrap()
    }

    async fn put(app: &Router, uri: &str, body: impl Into<Body>) -> StatusCode {
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri(uri)
            .body(body.into())
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    async fn get(app: &Router, uri: &str) -> axum::http::Response<Body> {
        let req = axum::http::Request::builder()
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn gated_put_narinfo_refuses_an_unsigned_narinfo() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let app = gated_app(dir.path(), vec![uploader.public_key_string()], None);

        let status = put(&app, "/gate.narinfo", gate_narinfo().serialize()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            get(&app, "/gate.narinfo").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn gated_put_narinfo_refuses_a_narinfo_signed_by_a_non_upload_key() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let stranger = CacheSigner::generate("ci-1".to_string());
        let app = gated_app(dir.path(), vec![uploader.public_key_string()], None);

        let mut info = gate_narinfo();
        info.signatures.push(stranger.sign_narinfo(&info));
        assert_eq!(
            put(&app, "/gate.narinfo", info.serialize()).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            get(&app, "/gate.narinfo").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn gated_put_narinfo_refuses_a_signed_narinfo_under_another_hash() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let app = gated_app(dir.path(), vec![uploader.public_key_string()], None);

        let mut info = gate_narinfo();
        info.signatures.push(uploader.sign_narinfo(&info));
        assert_eq!(
            put(&app, "/other.narinfo", info.serialize()).await,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn gated_put_narinfo_accepts_an_upload_key_signature_and_adds_the_origin_signature() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let origin = Arc::new(CacheSigner::generate("origin-1".to_string()));
        let app = gated_app(
            dir.path(),
            vec![uploader.public_key_string()],
            Some(origin.clone()),
        );

        upload_nar(&app, &gate_entry()).await;
        let mut info = gate_narinfo();
        info.signatures.push(uploader.sign_narinfo(&info));
        assert_eq!(
            put(&app, "/gate.narinfo", info.serialize()).await,
            StatusCode::OK
        );

        let resp = get(&app, "/gate.narinfo").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let stored = NarInfo::parse(&body_string(resp).await).unwrap();
        assert_eq!(stored.signatures.len(), 2);
        let origin_pk = origin.public_key_string();
        assert!(stored.signatures.iter().any(|s| {
            crate::signing::verify_narinfo_signature(&stored, s, &origin_pk).unwrap_or(false)
        }));
        assert!(crate::signing::narinfo_signed_by_any(
            &stored,
            &[uploader.public_key_string()]
        ));
    }

    #[tokio::test]
    async fn gated_put_nar_never_overwrites_an_existing_blob() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let app = gated_app(dir.path(), vec![uploader.public_key_string()], None);

        assert_eq!(
            put(&app, "/nar/gate.nar.zst", b"first".to_vec()).await,
            StatusCode::OK
        );
        assert_eq!(
            put(&app, "/nar/gate.nar.zst", b"second".to_vec()).await,
            StatusCode::OK
        );
        assert_eq!(
            body_bytes(get(&app, "/nar/gate.nar.zst").await).await,
            b"first"
        );
    }

    #[tokio::test]
    async fn ungated_put_nar_still_overwrites_and_unsigned_narinfo_is_still_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        assert_eq!(
            put(&app, "/nar/gate.nar.zst", b"first".to_vec()).await,
            StatusCode::OK
        );
        assert_eq!(
            put(&app, "/nar/gate.nar.zst", b"second".to_vec()).await,
            StatusCode::OK
        );
        assert_eq!(
            body_bytes(get(&app, "/nar/gate.nar.zst").await).await,
            b"second"
        );
        upload_nar(&app, &gate_entry()).await;
        assert_eq!(
            put(&app, "/gate.narinfo", gate_narinfo().serialize()).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn serve_refuses_a_malformed_upload_key_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let config = CacheConfig {
            listen: "127.0.0.1:0".to_string(),
            upload_keys: vec!["not-a-key".to_string()],
            ..CacheConfig::default()
        };
        let err = serve(config, storage)
            .await
            .expect_err("a bad key must refuse startup");
        assert!(err.to_string().contains("not-a-key"), "{err}");
    }

    #[tokio::test]
    async fn put_narinfo_bad_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());

        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/bad.narinfo")
            .body(Body::from(vec![0xFF, 0xFE, 0xFD]))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    const RUST_STD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1";
    const TOOLCHAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2";

    /// The cid receipt (2026-10-26), over HTTP: `rust-stable-with-components`
    /// arrived with `References:` empty while its NAR names `rust-std`, which
    /// the cache holds. The upload is refused with its reason, nothing is
    /// stored for it, and the sibling it names is still served.
    #[tokio::test]
    async fn put_narinfo_refuses_an_entry_that_omits_a_reference_its_nar_names() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let std_entry = entry(RUST_STD, &[]);
        let text = upload_nar(&app, &std_entry).await;
        assert_eq!(put(&app, &format!("/{RUST_STD}.narinfo"), text).await, StatusCode::OK);

        let link = format!("/nix/store/{RUST_STD}-rust-std/lib/rustlib");
        let toolchain = sui_castore::storage::admission::fixture::entry(TOOLCHAIN, "rust-stable", link.as_bytes(), &[]);
        let poisoned = upload_nar(&app, &toolchain).await;
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/{TOOLCHAIN}.narinfo"))
            .body(Body::from(poisoned))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let reason = body_string(resp).await;
        assert!(reason.contains(RUST_STD), "the refusal names the omitted path: {reason}");
        assert_eq!(get(&app, &format!("/{TOOLCHAIN}.narinfo")).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, &format!("/{RUST_STD}.narinfo")).await.status(), StatusCode::OK);

        let fixed = sui_castore::storage::admission::fixture::entry(
            TOOLCHAIN,
            "rust-stable",
            link.as_bytes(),
            &[&format!("{RUST_STD}-pkg")],
        );
        assert_eq!(put(&app, &format!("/{TOOLCHAIN}.narinfo"), fixed.text).await, StatusCode::OK);
    }

    /// A narinfo whose hashes do not describe the uploaded NAR (two builders'
    /// bytes under one URL, or a truncated upload) is refused, and a narinfo
    /// whose NAR was never uploaded is refused too.
    #[tokio::test]
    async fn put_narinfo_refuses_hashes_that_do_not_match_the_nar() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let e = entry("abc", &[]);
        assert_eq!(put(&app, "/abc.narinfo", e.text.clone()).await, StatusCode::BAD_REQUEST, "NAR missing");

        let old_layout = "nar/abcabcabcabcabcabcabcabcabcabcab.nar";
        assert_eq!(put(&app, &format!("/{old_layout}"), b"other builder's bytes".to_vec()).await, StatusCode::OK);
        let lie = e.text.replace(&e.url, old_layout);
        assert_eq!(put(&app, "/abc.narinfo", lie).await, StatusCode::BAD_REQUEST, "bytes differ");
        assert_eq!(get(&app, "/abc.narinfo").await.status(), StatusCode::NOT_FOUND);
    }

    /// A content-keyed NAR name is a claim about the bytes: an upload that
    /// does not hash to its name is refused, so one name never holds two
    /// builders' bytes. The right bytes are accepted.
    #[tokio::test]
    async fn put_nar_refuses_bytes_that_do_not_hash_to_their_content_keyed_name() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let e = entry("abc", &[]);
        assert_eq!(put(&app, &format!("/{}", e.url), b"other builder's bytes".to_vec()).await, StatusCode::BAD_REQUEST);
        assert_eq!(get(&app, &format!("/{}", e.url)).await.status(), StatusCode::NOT_FOUND, "nothing stored");
        assert_eq!(put(&app, &format!("/{}", e.url), e.nar_file.clone()).await, StatusCode::OK);
        assert_eq!(body_bytes(get(&app, &format!("/{}", e.url)).await).await, e.nar_file);
    }

    /// An uploaded narinfo passes through admission and signing with every
    /// field it carried: provenance and fields sui does not know are served
    /// back as they arrived.
    #[tokio::test]
    async fn put_then_get_keeps_provenance_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let signer = Arc::new(CacheSigner::generate("origin".to_string()));
        let config = CacheConfig { sign_unauthenticated_uploads: true, ..CacheConfig::default() };
        let app = build_router(AppState { storage, config, signer: Some(signer) });
        let text = upload_nar(&app, &entry("abc", &[])).await;
        let text = format!("{text}Provenance: host=ryn engine=cppnix pusher=nix-2.31.5\nSystem: aarch64-darwin\n");
        assert_eq!(put(&app, "/abc.narinfo", text).await, StatusCode::OK);
        let served = body_string(get(&app, "/abc.narinfo").await).await;
        assert!(served.contains("Provenance: host=ryn engine=cppnix pusher=nix-2.31.5\n"), "{served}");
        assert!(served.contains("System: aarch64-darwin\n"), "{served}");
        assert!(served.contains("Sig: origin:"), "{served}");
    }

    /// A signature is a vouch: by default an upload no upload key
    /// authenticates is stored unsigned, even with a signer configured; an
    /// authenticated upload is signed.
    #[tokio::test]
    async fn an_unauthenticated_upload_is_not_signed_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalStorage::new(dir.path()));
        let origin = Arc::new(CacheSigner::generate("origin".to_string()));
        let app = build_router(AppState { storage, config: CacheConfig::default(), signer: Some(origin.clone()) });
        assert!(!CacheConfig::default().sign_unauthenticated_uploads);
        let text = upload_nar(&app, &entry("abc", &[])).await;
        assert_eq!(put(&app, "/abc.narinfo", text).await, StatusCode::OK);
        let served = body_string(get(&app, "/abc.narinfo").await).await;
        assert!(!served.contains("Sig: origin:"), "an open upload must not carry the origin's vouch: {served}");

        let dir = tempfile::tempdir().unwrap();
        let uploader = CacheSigner::generate("ci-1".to_string());
        let app = gated_app(dir.path(), vec![uploader.public_key_string()], Some(origin));
        let e = entry("abc", &[]);
        upload_nar(&app, &e).await;
        let mut info = NarInfo::parse(&e.text).unwrap();
        info.signatures.push(uploader.sign_narinfo(&info));
        assert_eq!(put(&app, "/abc.narinfo", info.serialize()).await, StatusCode::OK);
        assert!(body_string(get(&app, "/abc.narinfo").await).await.contains("Sig: origin:"), "authenticated: signed");
    }

    /// The old layout stays readable: an entry whose NAR sui stored under
    /// `nar/<store-hash>.nar.zst` before content keying is still admitted
    /// and served end to end.
    #[tokio::test]
    async fn an_entry_in_the_old_store_hash_layout_is_still_admitted_and_served() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let e = entry("abc", &[]);
        let old_url = "nar/abc.nar";
        assert_eq!(put(&app, &format!("/{old_url}"), e.nar_file.clone()).await, StatusCode::OK);
        let text = e.text.replace(&e.url, old_url);
        assert_eq!(put(&app, "/abc.narinfo", text).await, StatusCode::OK);
        let served = NarInfo::parse(&body_string(get(&app, "/abc.narinfo").await).await).unwrap();
        assert_eq!(served.url, old_url);
        assert_eq!(body_bytes(get(&app, &format!("/{old_url}")).await).await, e.nar_file);
    }

    /// Serve-time admission: a stored entry that names another store path
    /// than its key, or does not parse, is a miss.
    #[tokio::test]
    async fn get_narinfo_serves_an_entry_stored_under_the_wrong_key_as_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(dir.path());
        let e = entry("abc", &[]);
        storage.put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture("xyz", &e.text)).await.unwrap();
        storage.put_narinfo(&sui_castore::AdmittedNarInfo::unchecked_fixture("abc", &e.text)).await.unwrap();
        let app = test_app(dir.path());
        assert_eq!(get(&app, "/xyz.narinfo").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/abc.narinfo").await.status(), StatusCode::OK);
    }

    /// The same gate holds when the cache is tiered: admission reads the NAR
    /// back through the tiers.
    #[tokio::test]
    async fn a_tiered_cache_refuses_the_same_poisoned_entry() {
        let dir = tempfile::tempdir().unwrap();
        let tier = |n: &str| -> Arc<dyn StorageBackend> { Arc::new(LocalStorage::new(dir.path().join(n))) };
        let storage: Arc<dyn StorageBackend> =
            Arc::new(crate::TieredBackend::new(tier("l1"), tier("l2"), tier("l3")));
        let app = build_router(AppState { storage, config: CacheConfig::default(), signer: None });
        let std_entry = entry(RUST_STD, &[]);
        let text = upload_nar(&app, &std_entry).await;
        assert_eq!(put(&app, &format!("/{RUST_STD}.narinfo"), text).await, StatusCode::OK);
        let link = format!("/nix/store/{RUST_STD}-rust-std/lib");
        let toolchain = sui_castore::storage::admission::fixture::entry(TOOLCHAIN, "rust-stable", link.as_bytes(), &[]);
        let poisoned = upload_nar(&app, &toolchain).await;
        assert_eq!(put(&app, &format!("/{TOOLCHAIN}.narinfo"), poisoned).await, StatusCode::BAD_REQUEST);
    }
}
