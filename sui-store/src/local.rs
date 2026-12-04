//! Local store implementation — reads /nix/store + existing SQLite DB via SeaORM.

use std::path::Path;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Database};
use sea_orm::ActiveModelTrait;
use sea_orm::ActiveValue::Set;
use sui_compat::store_path::StorePath;

use crate::entity::{derivation_output, reference, valid_path};
use crate::traits::{PathInfo, Store, StoreError, StoreResult};

/// Controls whether the local store database is opened read-only or read-write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalStoreMode {
    /// Open the database in read-only mode (default for `open()`).
    ReadOnly,
    /// Open the database in read-write mode (for `open_rw()`).
    ReadWrite,
}

/// Local Nix store backed by the filesystem and SQLite database.
pub struct LocalStore {
    db: DatabaseConnection,
    store_dir: String,
}

impl LocalStore {
    /// Open the local store in read-only mode using the existing Nix database.
    ///
    /// Default path: `/nix/var/nix/db/db.sqlite`.
    /// Accepts any type convertible to a path (`&str`, `&Path`, `PathBuf`, etc.).
    pub async fn open(db_path: impl AsRef<Path>) -> StoreResult<Self> {
        Self::open_inner(db_path.as_ref(), "/nix/store", LocalStoreMode::ReadOnly).await
    }

    /// Open the local store in read-write mode.
    ///
    /// The database file must already exist. Use this when you need to
    /// register paths, add signatures, or perform garbage collection.
    pub async fn open_rw(db_path: impl AsRef<Path>) -> StoreResult<Self> {
        Self::open_inner(db_path.as_ref(), "/nix/store", LocalStoreMode::ReadWrite).await
    }

    /// Open with a custom store directory (for testing).
    pub async fn open_with_dir(
        db_path: impl AsRef<Path>,
        store_dir: impl AsRef<Path>,
    ) -> StoreResult<Self> {
        Self::open_inner(
            db_path.as_ref(),
            store_dir.as_ref().to_str().unwrap_or("/nix/store"),
            LocalStoreMode::ReadOnly,
        )
        .await
    }

    /// Open with a custom store directory in read-write mode (for testing).
    pub async fn open_rw_with_dir(
        db_path: impl AsRef<Path>,
        store_dir: impl AsRef<Path>,
    ) -> StoreResult<Self> {
        Self::open_inner(
            db_path.as_ref(),
            store_dir.as_ref().to_str().unwrap_or("/nix/store"),
            LocalStoreMode::ReadWrite,
        )
        .await
    }

    async fn open_inner(db_path: &Path, store_dir: &str, mode: LocalStoreMode) -> StoreResult<Self> {
        let db_path_str = db_path.to_str().ok_or_else(|| {
            StoreError::Database("database path is not valid UTF-8".to_string())
        })?;
        let url = match mode {
            LocalStoreMode::ReadOnly => format!("sqlite://{db_path_str}?mode=ro"),
            LocalStoreMode::ReadWrite => format!("sqlite://{db_path_str}"),
        };
        let wait = busy_wait();
        let mut options = sea_orm::ConnectOptions::new(url);
        options.acquire_timeout(wait).sqlx_logging(false).map_sqlx_sqlite_opts(move |o| o.busy_timeout(wait));
        let db = Database::connect(options).await.map_err(db_err)?;

        Ok(Self {
            db,
            store_dir: store_dir.to_string(),
        })
    }

    /// Get the database connection for direct queries.
    #[must_use]
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Get the store directory path.
    #[must_use]
    /// Registers the outputs of every valid `.drv` that has none recorded, returning those drvs.
    ///
    /// # Errors
    ///
    /// When the database cannot be read or written, or a drv file cannot be parsed.
    pub async fn repair_derivation_outputs(&self, dry_run: bool) -> StoreResult<Vec<String>> {
        let drvs = valid_path::Entity::find()
            .filter(valid_path::Column::Path.like("%.drv"))
            .all(&self.db)
            .await
            .map_err(db_err)?;
        let mut repaired = Vec::new();
        for drv in drvs {
            let recorded = derivation_output::Entity::find()
                .filter(derivation_output::Column::Drv.eq(drv.id))
                .one(&self.db)
                .await
                .map_err(db_err)?;
            if recorded.is_some() {
                continue;
            }
            let outputs = self.read_derivation_outputs(&drv.path)?;
            if outputs.is_empty() {
                continue;
            }
            if !dry_run {
                self.register_derivation_outputs(drv.id, outputs).await?;
            }
            repaired.push(drv.path);
        }
        Ok(repaired)
    }

    /// Valid non-drv paths this machine built without a signature (`ultimate = 0`, no sigs): what sui's builder registers.
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn unsigned_local_builds(&self) -> StoreResult<Vec<String>> {
        let rows = valid_path::Entity::find()
            .filter(valid_path::Column::Ultimate.eq(0))
            .filter(valid_path::Column::Sigs.is_null())
            .filter(valid_path::Column::Path.not_like("%.drv"))
            .all(&self.db)
            .await
            .map_err(db_err)?;
        Ok(rows.into_iter().map(|r| r.path).collect())
    }

    /// Every valid path with its recorded NAR hash and references, in two
    /// queries: the bulk read a reconciler compares against what it
    /// published (`sui cache watch`), without one query per path.
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn path_digests(&self) -> StoreResult<Vec<(String, String, Vec<String>)>> {
        let paths = valid_path::Entity::find().all(&self.db).await.map_err(db_err)?;
        let by_id: std::collections::HashMap<i64, &str> = paths.iter().map(|p| (p.id, p.path.as_str())).collect();
        let mut refs: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
        for r in reference::Entity::find().all(&self.db).await.map_err(db_err)? {
            if let Some(target) = by_id.get(&r.reference) {
                refs.entry(r.referrer).or_default().push((*target).to_string());
            }
        }
        Ok(paths
            .iter()
            .map(|p| (p.path.clone(), p.hash.clone(), refs.remove(&p.id).unwrap_or_default()))
            .collect())
    }

    pub async fn max_path_id(&self) -> StoreResult<i64> {
        use sea_orm::QuerySelect;
        let max: Option<Option<i64>> = valid_path::Entity::find()
            .select_only()
            .column_as(valid_path::Column::Id.max(), "max_id")
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(db_err)?;
        Ok(max.flatten().unwrap_or(0))
    }
    pub async fn paths_after(&self, after: i64, limit: u64) -> StoreResult<Vec<(i64, String)>> {
        use sea_orm::QuerySelect;
        valid_path::Entity::find()
            .select_only()
            .column(valid_path::Column::Id)
            .column(valid_path::Column::Path)
            .filter(valid_path::Column::Id.gt(after))
            .order_by_asc(valid_path::Column::Id)
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(db_err)
    }
    pub async fn path_of_hash(&self, hash: &str) -> StoreResult<Option<String>> {
        use sea_orm::QuerySelect;
        let (lo, hi) = self.hash_range(hash);
        valid_path::Entity::find()
            .select_only()
            .column(valid_path::Column::Path)
            .filter(valid_path::Column::Path.gte(lo))
            .filter(valid_path::Column::Path.lt(hi))
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(db_err)
    }
    pub async fn path_digests_of(&self, hashes: &[String]) -> StoreResult<Vec<(String, String, Vec<String>)>> {
        use sea_orm::{Condition, QuerySelect};
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut wanted = Condition::any();
        for h in hashes {
            let (lo, hi) = self.hash_range(h);
            wanted = wanted.add(
                Condition::all()
                    .add(valid_path::Column::Path.gte(lo))
                    .add(valid_path::Column::Path.lt(hi)),
            );
        }
        let rows: Vec<(i64, String, String)> = valid_path::Entity::find()
            .select_only()
            .column(valid_path::Column::Id)
            .column(valid_path::Column::Path)
            .column(valid_path::Column::Hash)
            .filter(wanted)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(db_err)?;
        let ids: Vec<i64> = rows.iter().map(|(id, _, _)| *id).collect();
        let edges = reference::Entity::find()
            .filter(reference::Column::Referrer.is_in(ids))
            .all(&self.db)
            .await
            .map_err(db_err)?;
        let targets: Vec<i64> = edges.iter().map(|e| e.reference).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let mut names: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
        for chunk in targets.chunks(500) {
            let page: Vec<(i64, String)> = valid_path::Entity::find()
                .select_only()
                .column(valid_path::Column::Id)
                .column(valid_path::Column::Path)
                .filter(valid_path::Column::Id.is_in(chunk.iter().copied()))
                .into_tuple()
                .all(&self.db)
                .await
                .map_err(db_err)?;
            names.extend(page);
        }
        let mut refs: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
        for e in &edges {
            if let Some(target) = names.get(&e.reference) {
                refs.entry(e.referrer).or_default().push(target.clone());
            }
        }
        Ok(rows
            .into_iter()
            .map(|(id, path, hash)| (path, hash, refs.remove(&id).unwrap_or_default()))
            .collect())
    }

    fn hash_range(&self, hash: &str) -> (String, String) {
        (format!("{}/{hash}-", self.store_dir), format!("{}/{hash}.", self.store_dir))
    }

    /// Valid signed (substituted) paths registered at or after `since` (unix seconds), with their recorded references.
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn signed_since(&self, since: i64) -> StoreResult<Vec<(String, Vec<String>)>> {
        let rows = valid_path::Entity::find()
            .filter(valid_path::Column::Sigs.is_not_null())
            .filter(valid_path::Column::RegistrationTime.gte(since))
            .all(&self.db)
            .await
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let sp = StorePath::from_absolute_path(&row.path).map_err(|e| StoreError::PathNotFound(format!("{}: {e}", row.path)))?;
            let refs = self.query_path_info(&sp).await?.map(|i| i.references).unwrap_or_default();
            out.push((row.path, refs));
        }
        Ok(out)
    }

    /// Records each of `references` for `path` that is not recorded yet; returns those added.
    ///
    /// # Errors
    ///
    /// When `path` or a reference is not valid, or the database cannot be written.
    pub async fn add_missing_references(&self, path: &str, references: &[String], dry_run: bool) -> StoreResult<Vec<String>> {
        let row = self
            .find_by_path(path)
            .await?
            .ok_or_else(|| StoreError::PathNotFound(path.to_string()))?;
        let recorded: std::collections::BTreeSet<i64> = reference::Entity::find()
            .filter(reference::Column::Referrer.eq(row.id))
            .all(&self.db)
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|r| r.reference)
            .collect();
        let mut added = Vec::new();
        for reference_path in references {
            let target = self
                .find_by_path(reference_path)
                .await?
                .ok_or_else(|| StoreError::PathNotFound(reference_path.clone()))?;
            if recorded.contains(&target.id) {
                continue;
            }
            if !dry_run {
                reference::ActiveModel { referrer: Set(row.id), reference: Set(target.id) }
                    .insert(&self.db)
                    .await
                    .map_err(db_err)?;
            }
            added.push(reference_path.clone());
        }
        Ok(added)
    }

    fn read_derivation_outputs(&self, drv_path: &str) -> StoreResult<Vec<(String, String)>> {
        let basename = drv_path.rsplit('/').next().unwrap_or_default();
        let bytes = std::fs::read(Path::new(&self.store_dir).join(basename)).map_err(StoreError::Io)?;
        let drv = sui_compat::derivation::Derivation::parse(&bytes).map_err(|e| {
            StoreError::Io(std::io::Error::other(format!("cannot register {drv_path}: {e}")))
        })?;
        Ok(drv
            .outputs
            .into_iter()
            .filter(|(_, o)| !o.path.is_empty())
            .map(|(name, o)| (name, o.path))
            .collect())
    }

    async fn register_derivation_outputs(&self, drv_id: i64, outputs: Vec<(String, String)>) -> StoreResult<()> {
        use sea_orm::sea_query::OnConflict;
        for (name, path) in outputs {
            derivation_output::Entity::insert(derivation_output::ActiveModel {
                drv: Set(drv_id),
                id: Set(name),
                path: Set(path),
            })
            .on_conflict(
                OnConflict::columns([derivation_output::Column::Drv, derivation_output::Column::Id])
                    .update_column(derivation_output::Column::Path)
                    .to_owned(),
            )
            .exec(&self.db)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    pub fn store_dir(&self) -> &str {
        &self.store_dir
    }

    async fn lock_store_path(&self, path: &str) -> StoreResult<crate::path_lock::PathLock> {
        let basename = path.rsplit('/').next().unwrap_or_default();
        crate::path_lock::PathLock::acquire_async(Path::new(&self.store_dir).join(basename)).await
    }

    fn unpack_at(&self, path: &str, nar: &[u8]) -> StoreResult<()> {
        let basename = path.rsplit('/').next().unwrap_or_default();
        let dest = Path::new(&self.store_dir).join(basename);
        if std::fs::symlink_metadata(&dest).is_ok() {
            let cleared = if dest.is_dir() { std::fs::remove_dir_all(&dest) } else { std::fs::remove_file(&dest) };
            cleared.map_err(StoreError::Io)?;
        }
        sui_compat::nar::unpack_nar(nar, &dest).map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))
    }

    /// Look up a ValidPath row by its full store path string.
    pub(crate) async fn find_by_path(&self, path: &str) -> StoreResult<Option<valid_path::Model>> {
        valid_path::Entity::find()
            .filter(valid_path::Column::Path.eq(path))
            .one(&self.db)
            .await
            .map_err(db_err)
    }

    /// Delete a valid path (DB rows + reference/derivation edges + on-disk
    /// bytes) addressed by its **stored** absolute path string. Unlike
    /// [`Store::delete_path`], this does not round-trip through `StorePath`
    /// (which hardcodes the logical `/nix/store` prefix), so it is correct for
    /// a chroot/temp store whose rows carry a physical prefix. Returns the bytes
    /// freed from disk.
    async fn delete_path_by_string(&self, abs_path: &str) -> StoreResult<u64> {
        use sea_orm::ConnectionTrait;

        let model = self.find_by_path(abs_path).await?;

        let fs_path = Path::new(abs_path);
        let freed = if fs_path.exists() {
            dir_size(fs_path)
        } else {
            0
        };

        if let Some(model) = model {
            let backend = self.db.get_database_backend();
            let del_refs = sea_orm::Statement::from_string(
                backend,
                format!(
                    "DELETE FROM Refs WHERE referrer = {} OR reference = {}",
                    model.id, model.id
                ),
            );
            self.db.execute(del_refs).await.map_err(db_err)?;

            let del_drv = sea_orm::Statement::from_string(
                backend,
                format!("DELETE FROM DerivationOutputs WHERE drv = {}", model.id),
            );
            self.db.execute(del_drv).await.map_err(db_err)?;

            let del_path = sea_orm::Statement::from_string(
                backend,
                format!("DELETE FROM ValidPaths WHERE id = {}", model.id),
            );
            self.db.execute(del_path).await.map_err(db_err)?;
        }

        if fs_path.exists() {
            if fs_path.is_dir() {
                std::fs::remove_dir_all(fs_path)?;
            } else {
                std::fs::remove_file(fs_path)?;
            }
        }

        Ok(freed)
    }

    /// Get the references (runtime dependencies) for a given ValidPath id.
    async fn get_references(&self, path_id: i64) -> StoreResult<Vec<String>> {
        let refs = reference::Entity::find()
            .filter(reference::Column::Referrer.eq(path_id))
            .all(&self.db)
            .await
            .map_err(db_err)?;

        let ref_ids: Vec<i64> = refs.iter().map(|r| r.reference).collect();
        if ref_ids.is_empty() {
            return Ok(vec![]);
        }

        let ref_paths = valid_path::Entity::find()
            .filter(valid_path::Column::Id.is_in(ref_ids))
            .all(&self.db)
            .await
            .map_err(db_err)?;

        Ok(ref_paths.into_iter().map(|p| p.path).collect())
    }

    /// Convert a ValidPath model to our PathInfo type.
    pub(crate) async fn model_to_path_info(&self, model: &valid_path::Model) -> StoreResult<PathInfo> {
        let references = self.get_references(model.id).await?;
        let signatures = model
            .sigs
            .as_ref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();

        Ok(PathInfo {
            path: model.path.clone(),
            nar_hash: model.hash.clone(),
            nar_size: model.nar_size.unwrap_or(0),
            references,
            deriver: model.deriver.clone(),
            signatures,
            registration_time: model.registration_time,
            content_address: model.ca.clone(),
        })
    }

    /// Create the Nix store schema tables in the database.
    ///
    /// This is used for testing and for initializing a new store database.
    /// Creates `ValidPaths`, `Refs`, and `DerivationOutputs` tables.
    pub async fn create_tables(&self) -> StoreResult<()> {
        use sea_orm::ConnectionTrait;
        let backend = self.db.get_database_backend();

        let valid_paths_sql = sea_orm::Schema::new(backend)
            .create_table_from_entity(valid_path::Entity);
        self.db.execute(backend.build(&valid_paths_sql)).await.map_err(db_err)?;

        let refs_sql = sea_orm::Schema::new(backend)
            .create_table_from_entity(reference::Entity);
        self.db.execute(backend.build(&refs_sql)).await.map_err(db_err)?;

        let drv_outputs_sql = sea_orm::Schema::new(backend)
            .create_table_from_entity(derivation_output::Entity);
        self.db.execute(backend.build(&drv_outputs_sql)).await.map_err(db_err)?;

        Ok(())
    }

    /// Open an in-memory SQLite database with schema created.
    ///
    /// Useful for testing. Creates all tables and returns a read-write store.
    pub async fn open_in_memory() -> StoreResult<Self> {
        Self::open_in_memory_with_dir("/nix/store").await
    }

    /// Open an in-memory SQLite database with schema and a custom store dir.
    pub async fn open_in_memory_with_dir(store_dir: &str) -> StoreResult<Self> {
        let db = Database::connect("sqlite::memory:").await.map_err(db_err)?;
        let store = Self {
            db,
            store_dir: store_dir.to_string(),
        };
        store.create_tables().await?;
        Ok(store)
    }
}

#[async_trait::async_trait]
impl Store for LocalStore {
    async fn query_path_info(&self, path: &StorePath) -> StoreResult<Option<PathInfo>> {
        let abs_path = path.to_absolute_path();
        match self.find_by_path(&abs_path).await? {
            Some(model) => Ok(Some(self.model_to_path_info(&model).await?)),
            None => Ok(None),
        }
    }

    async fn is_valid_path(&self, path: &StorePath) -> StoreResult<bool> {
        let abs_path = path.to_absolute_path();
        Ok(self.find_by_path(&abs_path).await?.is_some())
    }

    async fn query_all_valid_paths(&self) -> StoreResult<Vec<StorePath>> {
        let paths = valid_path::Entity::find()
            .order_by_asc(valid_path::Column::Path)
            .all(&self.db)
            .await
            .map_err(db_err)?;

        Ok(paths
            .into_iter()
            .filter_map(|p| StorePath::from_absolute_path(&p.path).ok())
            .collect())
    }

    async fn register_path(&self, info: &PathInfo) -> StoreResult<()> {
        let nar_hash = info.typed_nar_hash()?;

        // Build the sigs string (space-separated signatures).
        let sigs = if info.signatures.is_empty() {
            None
        } else {
            Some(info.signatures.join(" "))
        };

        let drv_outputs = if info.path.ends_with(".drv") {
            Some(self.read_derivation_outputs(&info.path)?)
        } else {
            None
        };

        let mut reference_ids: Vec<Option<i64>> = Vec::with_capacity(info.references.len());
        for ref_path_str in &info.references {
            if *ref_path_str == info.path {
                reference_ids.push(None);
                continue;
            }
            let Some(ref_row) = self.find_by_path(ref_path_str).await? else {
                return Err(StoreError::PathNotFound(format!(
                    "cannot register {}: reference {ref_path_str} is not a valid path in this \
                     store. CppNix rejects this too; accepting it would record a path whose \
                     dependency the store does not know about, so a GC could collect it.",
                    info.path
                )));
            };
            reference_ids.push(Some(ref_row.id));
        }

        // Insert into ValidPaths.
        let new_path = valid_path::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            path: Set(info.path.clone()),
            hash: Set(nar_hash.to_string()),
            registration_time: Set(info.registration_time),
            deriver: Set(info.deriver.clone()),
            nar_size: Set(Some(info.nar_size)),
            ultimate: Set(Some(0)),
            sigs: Set(sigs),
            ca: Set(info.content_address.clone()),
        };

        let inserted = new_path.insert(&self.db).await.map_err(db_err)?;
        let path_id = inserted.id;

        // Insert reference edges into Refs. Every reference was resolved
        // above, before the ValidPaths row existed: a refusal leaves no row.
        //
        // ── ★ AN UNKNOWN REFERENCE IS A REFUSAL, NOT A DROPPED EDGE ───────
        // This used to be `if let Some(ref_row) = ...` with no else: a
        // reference naming a path this store has never heard of was silently
        // discarded and the registration reported success. The result is a
        // store that believes a path has no dependency on something it
        // genuinely depends on — so a GC can collect the referent out from
        // under it, and a closure walk under-reports.
        //
        // CppNix does the opposite, and it is worth naming precisely because
        // sui is supposed to be byte-compatible with it: `registerValidPaths`
        // calls `queryValidPathId` for every reference and throws
        // `InvalidPath("path '%s' is not valid")` on a miss, inside the
        // transaction, so the whole registration rolls back
        // (`local-store.cc:800-803`, `:935-937` in 2.34.4).
        //
        // So sui-as-daemon was ACCEPTING exactly what CppNix-as-daemon
        // REJECTS. That is not a laxness to tolerate: it is the same
        // "declares a dependency it never supplies" disease that lets a `.drv`
        // carry an inputSrc nothing produced, seen from the store side.
        for reference_id in reference_ids {
            let new_ref = reference::ActiveModel {
                referrer: Set(path_id),
                reference: Set(reference_id.unwrap_or(path_id)),
            };
            new_ref.insert(&self.db).await.map_err(db_err)?;
        }

        if let Some(outputs) = drv_outputs {
            self.register_derivation_outputs(path_id, outputs).await?;
        }

        Ok(())
    }

    async fn add_nar_at(&self, info: &PathInfo, nar_data: &[u8]) -> StoreResult<()> {
        self.add_nar_at_with(info, nar_data, false).await
    }

    async fn add_nar_at_with(&self, info: &PathInfo, nar_data: &[u8], repair: bool) -> StoreResult<()> {
        info.typed_nar_hash()?;
        let _lock = self.lock_store_path(&info.path).await?;
        if self.find_by_path(&info.path).await?.is_some() {
            if repair {
                self.unpack_at(&info.path, nar_data)?;
            }
            return Ok(());
        }
        self.unpack_at(&info.path, nar_data)?;
        self.register_path(info).await
    }

    async fn add_to_store(
        &self,
        name: &str,
        nar_data: &[u8],
        references: &[String],
    ) -> StoreResult<PathInfo> {
        self.add_to_store_from_dump(
            name,
            nar_data,
            &sui_compat::content_address::ContentAddressMethod::Recursive,
            sui_compat::hash::HashAlgorithm::Sha256,
            references,
            false,
        )
        .await
    }

    async fn add_to_store_from_dump(
        &self,
        name: &str,
        dump: &[u8],
        method: &sui_compat::content_address::ContentAddressMethod,
        algo: sui_compat::hash::HashAlgorithm,
        references: &[String],
        repair: bool,
    ) -> StoreResult<PathInfo> {
        use sha2::{Digest, Sha256};
        use sui_compat::content_address::{make_fixed_output_path_from_ca, render_content_address, ContentAddressMethod};
        use sui_compat::hash::NixHash;

        let nar = match method {
            ContentAddressMethod::Recursive => dump.to_vec(),
            _ => {
                let mut nar = Vec::new();
                let node = sui_compat::nar::NarNode::Regular { executable: false, contents: dump.to_vec() };
                sui_compat::nar::NarWriter::write(&mut nar, &node)
                    .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;
                nar
            }
        };
        let ca_hash = NixHash::of(algo, dump);
        let store_path = make_fixed_output_path_from_ca(&self.store_dir, method, &ca_hash, references, name)
            .map_err(|e| StoreError::Internal(e.to_string()))?;

        if !repair {
            if let Some(existing) = self.find_by_path(&store_path).await? {
                return self.model_to_path_info(&existing).await;
            }
        }
        let _lock = self.lock_store_path(&store_path).await?;
        if let Some(existing) = self.find_by_path(&store_path).await? {
            if repair {
                self.unpack_at(&store_path, &nar)?;
            }
            return self.model_to_path_info(&existing).await;
        }
        self.unpack_at(&store_path, &nar)?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let info = PathInfo {
            path: store_path,
            nar_hash: format!("sha256:{}", hex_encode(&Sha256::digest(&nar))),
            nar_size: nar.len() as i64,
            references: references.to_vec(),
            deriver: None,
            signatures: vec![],
            registration_time: now,
            content_address: Some(render_content_address(method, &ca_hash)),
        };
        self.register_path(&info).await?;
        Ok(info)
    }

    async fn add_signatures(&self, path: &StorePath, signatures: &[String]) -> StoreResult<()> {
        let abs = path.to_absolute_path();
        let Some(model) = self.find_by_path(&abs).await? else {
            return Err(StoreError::PathNotFound(format!("path '{abs}' is not valid")));
        };
        let mut sigs: std::collections::BTreeSet<String> = model
            .sigs
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(String::from)
            .collect();
        sigs.extend(signatures.iter().cloned());
        let mut active: valid_path::ActiveModel = model.into();
        active.sigs = Set(Some(sigs.into_iter().collect::<Vec<_>>().join(" ")));
        active.update(&self.db).await.map_err(db_err)?;
        Ok(())
    }

    async fn query_derivation_output_map(&self, drv: &StorePath) -> StoreResult<Option<Vec<(String, String)>>> {
        let Some(model) = self.find_by_path(&drv.to_absolute_path()).await? else {
            return Ok(None);
        };
        let rows = derivation_output::Entity::find()
            .filter(derivation_output::Column::Drv.eq(model.id))
            .order_by_asc(derivation_output::Column::Id)
            .all(&self.db)
            .await
            .map_err(db_err)?;
        Ok(Some(rows.into_iter().map(|r| (r.id, r.path)).collect()))
    }

    async fn query_referrers(&self, path: &StorePath) -> StoreResult<Vec<StorePath>> {
        Ok(self
            .referrers_of(&path.to_absolute_path())
            .await?
            .iter()
            .filter_map(|p| StorePath::from_absolute_path(p).ok())
            .collect())
    }

    async fn query_valid_derivers(&self, path: &StorePath) -> StoreResult<Vec<String>> {
        let rows = derivation_output::Entity::find()
            .filter(derivation_output::Column::Path.eq(path.to_absolute_path()))
            .all(&self.db)
            .await
            .map_err(db_err)?;
        let ids: Vec<i64> = rows.iter().map(|r| r.drv).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut drvs: Vec<String> = valid_path::Entity::find()
            .filter(valid_path::Column::Id.is_in(ids))
            .all(&self.db)
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|m| m.path)
            .collect();
        drvs.sort();
        drvs.dedup();
        Ok(drvs)
    }

    async fn query_path_from_hash_part(&self, hash_part: &str) -> StoreResult<Option<String>> {
        if hash_part.len() != sui_compat::store_path::STORE_PATH_HASH_LEN {
            return Err(StoreError::Internal(format!("invalid hash part '{hash_part}'")));
        }
        let prefix = format!("{}/{hash_part}", sui_compat::store_path::DEFAULT_STORE_DIR);
        let row = valid_path::Entity::find()
            .filter(valid_path::Column::Path.gte(prefix.as_str()))
            .order_by_asc(valid_path::Column::Path)
            .one(&self.db)
            .await
            .map_err(db_err)?;
        Ok(row.map(|m| m.path).filter(|p| p.starts_with(&format!("{prefix}-"))))
    }

    async fn gc_liveness(&self, extra_roots: &[String]) -> StoreResult<(Vec<String>, std::collections::HashSet<String>)> {
        self.liveness_with(extra_roots).await
    }

    async fn gc_delete(&self, paths: &[String], ignore_liveness: bool, extra_roots: &[String]) -> StoreResult<(Vec<String>, u64)> {
        self.delete_specific_with(paths, ignore_liveness, extra_roots).await
    }

    async fn collect_garbage(
        &self,
        options: &crate::traits::GcOptions,
    ) -> StoreResult<crate::traits::GcResult> {
        use std::collections::HashSet;

        // GC reasons in the BASENAME domain (`<hash>-<name>`), which is nix's
        // path identity and is independent of the store's physical prefix. This
        // makes reachability + garbage identification correct for BOTH the
        // canonical `/nix/store` store (where basename ⇄ absolute is a
        // bijection) AND a chroot/temp store at `<X>/nix/store` (where the DB
        // rows + on-disk paths carry the physical prefix). Keying on the
        // absolute/logical path instead would silently treat every temp-store
        // path as garbage, because `StorePath::to_absolute_path` hardcodes
        // `/nix/store`.
        let basename_of = |p: &str| -> Option<String> {
            p.rsplit('/').next().filter(|b| !b.is_empty()).map(str::to_string)
        };

        let (all_path_strings, reachable) = self.liveness().await?;

        // 4. Garbage = every valid path whose basename is not reachable.
        let garbage: Vec<String> = all_path_strings
            .into_iter()
            .filter(|p| basename_of(p).map(|b| !reachable.contains(&b)).unwrap_or(false))
            .collect();

        // 5. Delete unreachable paths (by their stored physical path).
        let mut freed: u64 = 0;
        let mut deleted: usize = 0;
        for path_str in &garbage {
            match self.delete_path_by_string(path_str).await {
                Ok(bytes) => {
                    freed += bytes;
                    deleted += 1;
                    if options.max_freed > 0 && freed >= options.max_freed {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        path = %path_str,
                        error = %e,
                        "failed to delete path during GC",
                    );
                }
            }
        }

        Ok(crate::traits::GcResult {
            paths_deleted: deleted,
            bytes_freed: freed,
        })
    }

    async fn verify_store(&self) -> StoreResult<crate::traits::VerifyResult> {
        use sha2::{Sha256, Digest};

        let all_paths = self.query_all_valid_paths().await?;
        let mut result = crate::traits::VerifyResult::default();

        for sp in &all_paths {
            result.total_checked += 1;
            let abs_path = sp.to_absolute_path();

            let info = match self.query_path_info(sp).await? {
                Some(info) => info,
                None => continue,
            };

            // Compute the NAR hash of the actual files on disk.
            let fs_path = Path::new(&abs_path);
            if !fs_path.exists() {
                result.corrupt.push(crate::traits::CorruptPath {
                    path: abs_path,
                    expected_hash: info.nar_hash.clone(),
                    actual_hash: "(missing from disk)".to_string(),
                });
                continue;
            }

            match nar_from_path(fs_path) {
                Ok(nar_data) => {
                    let hash_raw = Sha256::digest(&nar_data);
                    let actual_hash = format!("sha256:{}", hex_encode(&hash_raw));
                    if actual_hash != info.nar_hash {
                        result.corrupt.push(crate::traits::CorruptPath {
                            path: abs_path,
                            expected_hash: info.nar_hash.clone(),
                            actual_hash,
                        });
                    } else {
                        result.valid_count += 1;
                    }
                }
                Err(e) => {
                    tracing::warn!(path = %abs_path, error = %e, "failed to compute NAR hash");
                    result.corrupt.push(crate::traits::CorruptPath {
                        path: abs_path,
                        expected_hash: info.nar_hash.clone(),
                        actual_hash: format!("(error: {e})"),
                    });
                }
            }
        }

        Ok(result)
    }

    async fn delete_path(&self, path: &StorePath) -> StoreResult<u64> {
        // Delegate to the string-keyed core using the logical absolute path.
        self.delete_path_by_string(&path.to_absolute_path()).await
    }

    async fn optimise_store(&self, dry_run: bool) -> StoreResult<crate::traits::OptimiseResult> {
        use std::collections::HashMap;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let store_path = Path::new(&self.store_dir);
        if !store_path.exists() {
            return Ok(crate::traits::OptimiseResult::default());
        }

        let mut seen: HashMap<String, std::path::PathBuf> = HashMap::new();
        let mut saved = 0u64;
        let mut linked = 0u64;

        // Walk all top-level store entries.
        let entries = std::fs::read_dir(store_path)?;
        for top_entry in entries.flatten() {
            let top_path = top_entry.path();
            // Walk files within each store path (min_depth 1 skips the dir itself).
            walk_files_recursive(&top_path, &mut |file_path: &Path| {
                let metadata = match std::fs::metadata(file_path) {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if !metadata.is_file() {
                    return;
                }

                // Skip if already hard-linked (nlink > 1).
                #[cfg(unix)]
                if metadata.nlink() > 1 {
                    return;
                }

                // Hash the file.
                let hash = match sha256_file(file_path) {
                    Ok(h) => h,
                    Err(_) => return,
                };

                if let Some(existing) = seen.get(&hash) {
                    let size = metadata.len();
                    if dry_run {
                        // Just count — don't actually link.
                    } else {
                        // Replace `file_path` with a hard link to `existing`,
                        // crash-safely (seal I7). `optimise_link_over` hardlinks
                        // to a temp name in the SAME directory then atomically
                        // `rename`s it over the target — so a crash between the
                        // two steps leaves `file_path` as either the original or
                        // the linked replacement, NEVER absent (the old
                        // `remove_file` then `hard_link` window lost the file on
                        // a mid-op crash). On failure the original is untouched.
                        if optimise_link_over(existing, file_path, |src, dst| {
                            std::fs::hard_link(src, dst)
                        })
                        .is_err()
                        {
                            return;
                        }
                    }
                    saved += size;
                    linked += 1;
                } else {
                    seen.insert(hash, file_path.to_owned());
                }
            });
        }

        Ok(crate::traits::OptimiseResult {
            files_linked: linked,
            bytes_saved: saved,
        })
    }
}

/// Recursively walk files under a directory, calling `f` for each regular file.
fn walk_files_recursive(dir: &Path, f: &mut impl FnMut(&Path)) {
    if dir.is_file() {
        f(dir);
        return;
    }
    if !dir.is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            walk_files_recursive(&path, f);
        } else if path.is_file() {
            f(&path);
        }
    }
}

/// Compute the SHA-256 hash of a file, returning a hex string.
fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    use sha2::{Sha256, Digest};
    let data = std::fs::read(path)?;
    let hash = Sha256::digest(&data);
    Ok(hex_encode(&hash))
}

/// Crash-safely replace `target` with a hard link to `existing` (seal I7).
///
/// This is the store-optimise dedup step done the way nix's `optimisePath_`
/// does it: hard-link `existing` to a temporary name **in the same directory
/// as `target`** (same filesystem — a precondition for both `hard_link` and an
/// atomic `rename`), then `rename` the temp over `target`. POSIX `rename(2)` is
/// atomic within one filesystem, so at every instant `target` is either the
/// original file or the fully-linked replacement — the "file lost on a mid-op
/// crash" window of `remove_file`-then-`hard_link` is **unrepresentable** here.
///
/// On any error the temp link is cleaned up and `target` is left untouched.
///
/// `linker(existing, tmp)` performs the actual hard-link; it is a parameter so
/// tests can inject a failing linker and assert the original survives intact.
pub fn optimise_link_over<L>(existing: &Path, target: &Path, linker: L) -> std::io::Result<()>
where
    L: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let dir = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no parent directory")
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no file name")
        })?;

    // Temp name in the SAME directory: guarantees the hard link and the rename
    // both stay on `target`'s filesystem. `.optimise-tmp` + pid keeps concurrent
    // optimise passes from colliding on the temp name.
    let tmp = dir.join(format!(".{file_name}.optimise-tmp-{}", std::process::id()));

    // Defensive: a stale temp from a crashed previous pass would make hard_link
    // fail with AlreadyExists; clear it first.
    let _ = std::fs::remove_file(&tmp);

    // 1. Link the shared inode to the temp path.
    linker(existing, &tmp)?;

    // 2. Atomically swap the temp over the target. `target` is never absent.
    if let Err(e) = std::fs::rename(&tmp, target) {
        // Clean the temp; the ORIGINAL target is untouched (still on disk).
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    Ok(())
}

/// Derive the nix state directory (`…/var/nix`) for a given store directory.
///
/// nix lays out a store as `<prefix>/nix/store` alongside its state at
/// `<prefix>/nix/var/nix`, so the GC roots for a store live at
/// `<state>/nix/{gcroots,profiles}` — relative to the store's own physical
/// prefix, NOT a hardcoded system path. For the canonical `/nix/store` this is
/// `/nix/var/nix` (unchanged behavior); for a chroot/temp store at
/// `<X>/nix/store` it is `<X>/nix/var/nix` (which is what nix itself scans, and
/// what makes a `--store <X>` GC differential against `nix-store --gc` possible
/// without root).
///
/// The rule: replace a trailing `/store` with `/var/nix`
/// (`/nix/store` → `/nix/var/nix`, `<X>/nix/store` → `<X>/nix/var/nix`). If the
/// store dir does not end in `/store` we fall back to the canonical system
/// state dir so real-world behavior is never regressed.
impl LocalStore {
    /// The valid paths that refer to `path`, as stored (a temp-rooted store
    /// keeps its physical prefix).
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn referrers_of(&self, path: &str) -> StoreResult<Vec<String>> {
        let Some(model) = self.find_by_path(path).await? else {
            return Ok(Vec::new());
        };
        let ids: Vec<i64> = reference::Entity::find()
            .filter(reference::Column::Reference.eq(model.id))
            .all(&self.db)
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|r| r.referrer)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(valid_path::Entity::find()
            .filter(valid_path::Column::Id.is_in(ids))
            .order_by_asc(valid_path::Column::Path)
            .all(&self.db)
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|m| m.path)
            .collect())
    }

    /// Every valid path as stored, and the basenames reachable from the
    /// roots cppnix's collector starts from: the GC root links, the runtime
    /// roots of running processes, and the temp roots of builds in flight.
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn liveness(&self) -> StoreResult<(Vec<String>, std::collections::HashSet<String>)> {
        self.liveness_with(&[]).await
    }

    /// [`Self::liveness`] with `extra_roots` counted as roots.
    ///
    /// # Errors
    ///
    /// When the database cannot be read.
    pub async fn liveness_with(&self, extra_roots: &[String]) -> StoreResult<(Vec<String>, std::collections::HashSet<String>)> {
        use sea_orm::QueryOrder;
        let basename_of = |p: &str| -> Option<String> { p.rsplit('/').next().filter(|b| !b.is_empty()).map(str::to_string) };
        let state_dir = std::path::PathBuf::from(state_dir_for_store(&self.store_dir));
        let mut roots = find_gc_roots(&self.store_dir);
        roots.extend(find_runtime_roots(&self.store_dir).into_iter().map(|(path, _)| path));
        roots.extend(find_temp_roots(&state_dir, &self.store_dir).into_iter().map(|(path, _)| path));
        roots.extend(extra_roots.iter().cloned());
        let all_path_strings: Vec<String> = valid_path::Entity::find()
            .order_by_asc(valid_path::Column::Path)
            .all(&self.db)
            .await
            .map_err(db_err)?
            .into_iter()
            .map(|m| m.path)
            .collect();
        let mut refs_by_basename: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        for path_str in &all_path_strings {
            if let Some(bn) = basename_of(path_str)
                && let Some(model) = self.find_by_path(path_str).await?
            {
                let info = self.model_to_path_info(&model).await?;
                refs_by_basename.insert(bn, info.references.iter().filter_map(|r| basename_of(r)).collect());
            }
        }
        let mut reachable = std::collections::HashSet::new();
        let mut queue: Vec<String> = roots.iter().filter_map(|r| basename_of(r)).collect();
        while let Some(bn) = queue.pop() {
            if !reachable.insert(bn.clone()) {
                continue;
            }
            if let Some(refs) = refs_by_basename.get(&bn) {
                queue.extend(refs.iter().filter(|r| !reachable.contains(*r)).cloned());
            }
        }
        Ok((all_path_strings, reachable))
    }

    /// cppnix's `nix-store --delete`: each named path, after the dead paths
    /// that refer to it, unregistered and removed together; a path reachable
    /// from a root is refused with cppnix's message and nothing is deleted.
    ///
    /// # Errors
    ///
    /// When a named path is alive, or the store cannot be read or written.
    pub async fn delete_specific(&self, paths: &[String], ignore_liveness: bool) -> StoreResult<u64> {
        Ok(self.delete_specific_with(paths, ignore_liveness, &[]).await?.1)
    }

    /// [`Self::delete_specific`] with `extra_roots` counted as roots; returns
    /// the deleted paths and the bytes freed.
    ///
    /// # Errors
    ///
    /// When a named path is alive, or the store cannot be read or written.
    pub async fn delete_specific_with(
        &self,
        paths: &[String],
        ignore_liveness: bool,
        extra_roots: &[String],
    ) -> StoreResult<(Vec<String>, u64)> {
        let (_, reachable) =
            if ignore_liveness { (Vec::new(), std::collections::HashSet::new()) } else { self.liveness_with(extra_roots).await? };
        let basename = |p: &str| p.rsplit('/').next().unwrap_or_default().to_string();
        for p in paths {
            if reachable.contains(&basename(p)) {
                return Err(crate::traits::StoreError::StillAlive(p.clone()));
            }
        }
        let mut order: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<(String, bool)> = paths.iter().rev().map(|p| (p.clone(), false)).collect();
        while let Some((p, expanded)) = stack.pop() {
            if expanded {
                order.push(p);
                continue;
            }
            if !seen.insert(p.clone()) {
                continue;
            }
            stack.push((p.clone(), true));
            stack.extend(self.referrers_of(&p).await?.into_iter().map(|r| (r, false)));
        }
        let mut freed = 0;
        for p in &order {
            freed += self.delete_path_by_string(p).await?;
        }
        Ok((order, freed))
    }
}

/// How long a store call waits for the database while another process holds
/// it. cppnix retries a busy database without limit; the default here is an
/// hour, and `SUI_DB_BUSY_SECS` sets it.
fn busy_wait() -> std::time::Duration {
    let secs = std::env::var("SUI_DB_BUSY_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    std::time::Duration::from_secs(secs)
}

pub(crate) use crate::gc_roots::state_dir_for_store;

/// Find GC roots by scanning the store's own root directories.
///
/// Follows symlinks in `<state>/gcroots/` and `<state>/profiles/` (where
/// `<state>` is derived from `store_dir` via [`state_dir_for_store`]) to
/// discover which store paths are rooted.
pub fn find_gc_roots(store_dir: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let state_dir = state_dir_for_store(store_dir);
    let gc_dirs = [
        format!("{state_dir}/gcroots"),
        format!("{state_dir}/profiles"),
    ];

    for dir in &gc_dirs {
        let dir_path = Path::new(dir);
        if !dir_path.exists() {
            continue;
        }
        collect_gc_roots_from(dir_path, store_dir, &mut roots);
    }

    roots.sort();
    roots.dedup();
    roots
}

#[must_use]
pub fn find_root_links(state_dir: &Path, store_dir: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for dir in [state_dir.join("gcroots"), state_dir.join("profiles")] {
        root_links_in(&dir, store_dir, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

#[must_use]
pub fn find_runtime_roots(store_dir: &str) -> Vec<(String, String)> {
    let mut unchecked: Vec<(String, String)> = Vec::new();
    if let Ok(procs) = std::fs::read_dir("/proc") {
        for proc in procs.flatten() {
            let pid = proc.file_name().to_string_lossy().into_owned();
            if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let base = Path::new("/proc").join(&pid);
            for link in [base.join("exe"), base.join("cwd")] {
                if let Ok(t) = std::fs::read_link(&link) {
                    unchecked.push((t.to_string_lossy().into_owned(), link.to_string_lossy().into_owned()));
                }
            }
            if let Ok(fds) = std::fs::read_dir(base.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(t) = std::fs::read_link(fd.path()) {
                        unchecked.push((t.to_string_lossy().into_owned(), fd.path().to_string_lossy().into_owned()));
                    }
                }
            }
            let maps = base.join("maps");
            if let Ok(text) = std::fs::read_to_string(&maps) {
                for line in text.lines() {
                    if let Some(file) = line.split_whitespace().nth(5).filter(|f| f.starts_with('/')) {
                        unchecked.push((file.to_string(), maps.to_string_lossy().into_owned()));
                    }
                }
            }
            let environ = base.join("environ");
            if let Ok(bytes) = std::fs::read(&environ) {
                for target in store_paths_in(&String::from_utf8_lossy(&bytes), store_dir) {
                    unchecked.push((target, environ.to_string_lossy().into_owned()));
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    for file in ["/proc/sys/kernel/modprobe", "/proc/sys/kernel/fbsplash", "/proc/sys/kernel/poweroff_cmd"] {
        if let Ok(t) = std::fs::read_to_string(file) {
            unchecked.push((t, file.to_string()));
        }
    }
    #[cfg(not(target_os = "linux"))]
    if std::env::var("_NIX_TEST_NO_LSOF").as_deref() != Ok("1")
        && let Ok(out) = std::process::Command::new("/usr/sbin/lsof").args(["-n", "-w", "-F", "n"]).output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(path) = line.strip_prefix('n').filter(|p| p.starts_with('/')) {
                unchecked.push((path.to_string(), "{lsof}".to_string()));
            }
        }
    }
    let mut roots: Vec<(String, String)> = unchecked
        .into_iter()
        .filter_map(|(target, link)| store_root_of(&target, store_dir).map(|root| (link, root)))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

#[must_use]
pub fn find_temp_roots(state_dir: &Path, store_dir: &str) -> Vec<(String, String)> {
    let mut roots = Vec::new();
    let Ok(entries) = std::fs::read_dir(state_dir.join("temproots")) else {
        return roots;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(entry.path()) else {
            continue;
        };
        if file.try_lock().is_ok() {
            let _ = file.unlock();
            continue;
        }
        let Ok(contents) = std::fs::read(entry.path()) else {
            continue;
        };
        for root in contents.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            if let Some(path) = store_root_of(&String::from_utf8_lossy(root), store_dir) {
                roots.push((format!("{{temp:{name}}}"), path));
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn store_paths_in(text: &str, store_dir: &str) -> Vec<String> {
    let prefix = format!("{store_dir}/");
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(&prefix) {
        let tail = &rest[i + prefix.len()..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || "+-._?=".contains(c)))
            .unwrap_or(tail.len());
        if end > 0 && tail.as_bytes()[0].is_ascii_alphanumeric() {
            out.push(format!("{prefix}{}", &tail[..end]));
        }
        rest = &tail[end..];
    }
    out
}

fn root_links_in(path: &Path, store_dir: &str, found: &mut Vec<(String, String)>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let in_store = |target: &Path| store_root_of(&target.to_string_lossy(), store_dir);
    if meta.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                root_links_in(&entry.path(), store_dir, found);
            }
        }
    } else if meta.file_type().is_symlink() {
        let Ok(target) = std::fs::read_link(path) else {
            return;
        };
        if let Some(root) = in_store(&target) {
            found.push((path.to_string_lossy().into_owned(), root));
            return;
        }
        let target = path.parent().map_or(target.clone(), |p| p.join(&target));
        if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
            return;
        }
        if let Some(root) = std::fs::read_link(&target).ok().and_then(|t2| in_store(&t2)) {
            found.push((target.to_string_lossy().into_owned(), root));
        }
    } else if meta.is_file()
        && let Some(name) = path.file_name()
    {
        found.push((path.to_string_lossy().into_owned(), format!("{store_dir}/{}", name.to_string_lossy())));
    }
}

/// Recursively scan a directory for symlinks that root a store path — DIRECTLY/// Recursively scan a directory for symlinks that root a store path — DIRECTLY
/// or through an INDIRECT (`auto/`) two-hop chain (seal I6a).
///
/// A direct root is a symlink under `gcroots/`/`profiles/` whose target is
/// inside the store. An **indirect** root (nix's `gcroots/auto/<hash>`) points
/// at an *out-of-store* symlink (a user's `./result`) which in turn points into
/// the store; the store path it transitively resolves to must be treated live.
/// If sui only rooted direct targets, a `./result`-only-rooted build output
/// would be wrongly collected as dead — matched to nix's `findRoots` behavior.
fn collect_gc_roots_from(dir: &Path, store_dir: &str, roots: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_symlink() {
            if let Some(store_root) = resolve_symlink_to_store(&path, store_dir) {
                roots.push(store_root);
            }
        }
        if path.is_dir() && !path.is_symlink() {
            collect_gc_roots_from(&path, store_dir, roots);
        }
    }
}

/// Follow a gcroot symlink (chasing out-of-store indirect hops) until it lands
/// inside `store_dir`, returning the top-level store path it roots, or `None`.
///
/// Handles both cases with one bounded walk:
///   - **direct**: `gcroots/rootA -> <store_dir>/<hash>-pkgA` (first hop is in
///     the store).
///   - **indirect** (`auto/`): `gcroots/auto/<h> -> …/result -> <store_dir>/…`
///     (the middle hop leaves the store, so `<store_dir>` matches only after
///     chasing the out-of-store `result` symlink — nix's two-hop indirect root).
///
/// Hops are bounded (`MAX_HOPS`) so a symlink cycle can never loop forever.
/// Relative targets are resolved against the referring link's directory, the
/// same way the kernel resolves a symlink.
fn resolve_symlink_to_store(link: &Path, store_dir: &str) -> Option<String> {
    /// Bound on symlink hops — matches the spirit of the OS `SYMLOOP_MAX`; an
    /// `auto -> result -> store` indirect root is 2 hops.
    const MAX_HOPS: usize = 40;

    let mut current = link.to_path_buf();
    for _ in 0..MAX_HOPS {
        let target = std::fs::read_link(&current).ok()?;
        // Resolve a relative target against the referring link's directory,
        // exactly as the kernel would when following the symlink.
        let resolved = if target.is_absolute() {
            target
        } else {
            current.parent().map(|p| p.join(&target)).unwrap_or(target)
        };

        let resolved_str = resolved.to_string_lossy();
        if let Some(store_root) = store_root_of(&resolved_str, store_dir) {
            // Landed inside the store — this is the rooted store path.
            return Some(store_root);
        }

        // Not in the store yet. If the target is itself a symlink (an
        // out-of-store `./result`), chase it (the indirect-root hop). If it is
        // a regular path outside the store, it roots nothing.
        if resolved.is_symlink() {
            current = resolved;
        } else {
            return None;
        }
    }
    None
}

/// If `path_str` is inside `store_dir`, return the top-level store path (store
/// dir + first component); else `None`.
fn store_root_of(path_str: &str, store_dir: &str) -> Option<String> {
    let remainder = path_str.strip_prefix(store_dir)?;
    let first_component = remainder.trim_start_matches('/').split('/').next().unwrap_or("");
    (!first_component.is_empty()).then(|| format!("{store_dir}/{first_component}"))
}

/// Compute the NAR serialization of a filesystem path.
fn nar_from_path(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    use sui_compat::nar::NarWriter;

    let node = nar_node_from_path(path)?;
    let mut buf = Vec::new();
    NarWriter::write(&mut buf, &node).map_err(|e| {
        std::io::Error::other(format!("NAR write error: {e}"))
    })?;
    Ok(buf)
}

/// Build a `NarNode` tree from a filesystem path.
fn nar_node_from_path(path: &Path) -> Result<sui_compat::nar::NarNode, std::io::Error> {
    use sui_compat::nar::{NarEntry, NarNode};

    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        Ok(NarNode::Symlink {
            target: target.to_string_lossy().into_owned(),
        })
    } else if metadata.is_dir() {
        let mut entries: Vec<NarEntry> = Vec::new();
        let mut dir_entries: Vec<_> = std::fs::read_dir(path)?
            .filter_map(|e| e.ok())
            .collect();
        dir_entries.sort_by_key(|e| e.file_name());
        for entry in dir_entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let node = nar_node_from_path(&entry.path())?;
            entries.push(NarEntry { name, node });
        }
        Ok(NarNode::Directory { entries })
    } else {
        let contents = std::fs::read(path)?;
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        Ok(NarNode::Regular {
            executable,
            contents,
        })
    }
}

/// Calculate the total size of a file or directory on disk.
fn dir_size(path: &Path) -> u64 {
    if path.is_file() || path.is_symlink() {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    } else if path.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                total += dir_size(&entry.path());
            }
        }
        total
    } else {
        0
    }
}

/// Convert a SeaORM `DbErr` into a `StoreError::Database`.
fn db_err(e: sea_orm::DbErr) -> StoreError {
    StoreError::Database(e.to_string())
}

/// Encode bytes as lowercase hexadecimal.
fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    fn nar_hash(tag: &str) -> String {
        sui_compat::hash::NarHash::of(tag.as_bytes()).to_string()
    }

    // Integration tests require a real Nix store database.
    // These are run in Phase 3 integration tests against /nix/var/nix/db/db.sqlite.
    // Unit tests use in-memory SQLite — see tests/integration/.

    use super::*;

    // ── db_err helper ────────────────────────────────────────

    #[test]
    fn db_err_wraps_dberr_into_storeerror_database() {
        let dberr = sea_orm::DbErr::Custom("simulated failure".to_string());
        let store_err = db_err(dberr);
        match store_err {
            StoreError::Database(msg) => {
                assert!(msg.contains("simulated failure"));
            }
            other => panic!("expected Database, got {other:?}"),
        }
    }

    #[test]
    fn db_err_handles_record_not_found() {
        let dberr = sea_orm::DbErr::RecordNotFound("missing".to_string());
        let store_err = db_err(dberr);
        assert!(matches!(store_err, StoreError::Database(_)));
        assert!(store_err.to_string().contains("missing"));
    }

    #[test]
    fn db_err_handles_connection_failure() {
        let dberr = sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
            "no connection".to_string(),
        ));
        let store_err = db_err(dberr);
        assert!(matches!(store_err, StoreError::Database(_)));
    }

    // ── open() with non-utf8 path ────────────────────────────

    #[tokio::test]
    async fn open_with_nonexistent_path_errors() {
        let result = LocalStore::open("/this/path/does/not/exist/sui-test.sqlite").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn open_with_directory_path_errors() {
        // Pointing at a directory rather than a file should fail to open as sqlite
        let result = LocalStore::open("/tmp").await;
        assert!(result.is_err());
    }

    // ── open_with_dir() variants ─────────────────────────────

    #[tokio::test]
    async fn open_with_dir_nonexistent_db_errors() {
        let result = LocalStore::open_with_dir(
            "/this/does/not/exist/db.sqlite",
            "/nix/store",
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn open_with_dir_custom_store_dir_propagated() {
        // Open against an in-memory sqlite db built fresh — this is the default
        // sea-orm sqlite mode.
        // We can't actually open a real local store without ValidPaths schema,
        // but we can verify the function signature with a non-existent DB
        // and confirm the call properly returns an error.
        let result = LocalStore::open_with_dir(
            "/nonexistent/db.sqlite",
            "/custom/store",
        )
        .await;
        assert!(result.is_err());
    }

    // ── valid_path::Model constructors ───────────────────────

    #[test]
    fn valid_path_model_construct_minimal() {
        let model = valid_path::Model {
            id: 1,
            path: "/nix/store/abc-hello".to_string(),
            hash: "sha256:deadbeef".to_string(),
            registration_time: 1234567890,
            deriver: None,
            nar_size: None,
            ultimate: None,
            sigs: None,
            ca: None,
        };
        assert_eq!(model.id, 1);
        assert_eq!(model.path, "/nix/store/abc-hello");
        assert!(model.deriver.is_none());
        assert!(model.nar_size.is_none());
    }

    #[test]
    fn valid_path_model_construct_full() {
        let model = valid_path::Model {
            id: 42,
            path: "/nix/store/abc-hello".to_string(),
            hash: "sha256:deadbeef".to_string(),
            registration_time: 1234567890,
            deriver: Some("/nix/store/abc.drv".to_string()),
            nar_size: Some(5000),
            ultimate: Some(1),
            sigs: Some("key1:sig1 key2:sig2".to_string()),
            ca: Some("fixed:out:r:sha256:deadbeef".to_string()),
        };
        assert_eq!(model.id, 42);
        assert_eq!(model.nar_size, Some(5000));
        assert_eq!(model.ultimate, Some(1));
        assert!(model.sigs.as_ref().unwrap().contains("key1"));
    }

    #[test]
    fn valid_path_model_clone_independence() {
        let model = valid_path::Model {
            id: 1,
            path: "/nix/store/abc".to_string(),
            hash: "sha256:aaa".to_string(),
            registration_time: 100,
            deriver: None,
            nar_size: Some(1024),
            ultimate: None,
            sigs: None,
            ca: None,
        };
        let mut cloned = model.clone();
        cloned.id = 99;
        cloned.path = "/nix/store/other".to_string();
        assert_eq!(model.id, 1);
        assert_eq!(model.path, "/nix/store/abc");
        assert_eq!(cloned.id, 99);
    }

    #[test]
    fn valid_path_model_eq() {
        let a = valid_path::Model {
            id: 1,
            path: "/nix/store/abc".to_string(),
            hash: "sha256:aaa".to_string(),
            registration_time: 100,
            deriver: None,
            nar_size: None,
            ultimate: None,
            sigs: None,
            ca: None,
        };
        let b = a.clone();
        assert_eq!(a, b);

        let mut c = a.clone();
        c.id = 2;
        assert_ne!(a, c);
    }

    #[test]
    fn valid_path_model_debug_format() {
        let model = valid_path::Model {
            id: 7,
            path: "/nix/store/zzz-test".to_string(),
            hash: "sha256:bbb".to_string(),
            registration_time: 200,
            deriver: None,
            nar_size: None,
            ultimate: None,
            sigs: None,
            ca: None,
        };
        let debug = format!("{model:?}");
        assert!(debug.contains("zzz-test"));
        assert!(debug.contains("sha256:bbb"));
    }

    // ── reference::Model constructors ────────────────────────

    #[test]
    fn reference_model_construct() {
        let model = reference::Model {
            referrer: 1,
            reference: 2,
        };
        assert_eq!(model.referrer, 1);
        assert_eq!(model.reference, 2);
    }

    #[test]
    fn reference_model_eq() {
        let a = reference::Model {
            referrer: 5,
            reference: 10,
        };
        let b = reference::Model {
            referrer: 5,
            reference: 10,
        };
        assert_eq!(a, b);

        let c = reference::Model {
            referrer: 5,
            reference: 11,
        };
        assert_ne!(a, c);
    }

    #[test]
    fn reference_model_clone() {
        let a = reference::Model {
            referrer: 100,
            reference: 200,
        };
        let cloned = a.clone();
        assert_eq!(cloned.referrer, 100);
        assert_eq!(cloned.reference, 200);
    }

    // ── PathInfo conversion via model_to_path_info logic ─────
    // (We verify the conversion logic by directly constructing
    //  PathInfo as the function would, since model_to_path_info
    //  requires a real DB connection.)

    #[test]
    fn path_info_signatures_split_logic_no_sigs() {
        // Mirrors model_to_path_info's signatures handling
        let sigs: Option<String> = None;
        let result: Vec<String> = sigs
            .as_ref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        assert!(result.is_empty());
    }

    #[test]
    fn path_info_signatures_split_logic_single_sig() {
        let sigs: Option<String> = Some("cache.nixos.org-1:abc==".to_string());
        let result: Vec<String> = sigs
            .as_ref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], "cache.nixos.org-1:abc==");
    }

    #[test]
    fn path_info_signatures_split_logic_multiple_sigs() {
        let sigs: Option<String> = Some("k1:s1 k2:s2 k3:s3".to_string());
        let result: Vec<String> = sigs
            .as_ref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0], "k1:s1");
        assert_eq!(result[2], "k3:s3");
    }

    #[test]
    fn path_info_signatures_split_logic_extra_whitespace() {
        let sigs: Option<String> = Some("  k1:s1   k2:s2  ".to_string());
        let result: Vec<String> = sigs
            .as_ref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], "k1:s1");
        assert_eq!(result[1], "k2:s2");
    }

    #[test]
    fn path_info_nar_size_default_zero() {
        // Mirrors `model.nar_size.unwrap_or(0)` in model_to_path_info
        let nar_size: Option<i64> = None;
        assert_eq!(nar_size.unwrap_or(0), 0);
        let nar_size: Option<i64> = Some(5000);
        assert_eq!(nar_size.unwrap_or(0), 5000);
    }

    // ── LocalStoreMode enum ────────────────────────────────────

    #[test]
    fn local_store_mode_enum_variants() {
        let ro = LocalStoreMode::ReadOnly;
        let rw = LocalStoreMode::ReadWrite;
        assert_ne!(ro, rw);
        assert_eq!(ro, LocalStoreMode::ReadOnly);
        assert_eq!(rw, LocalStoreMode::ReadWrite);
    }

    #[test]
    fn local_store_mode_debug_format() {
        let ro = LocalStoreMode::ReadOnly;
        let rw = LocalStoreMode::ReadWrite;
        assert!(format!("{ro:?}").contains("ReadOnly"));
        assert!(format!("{rw:?}").contains("ReadWrite"));
    }

    #[test]
    fn local_store_mode_clone_copy() {
        let mode = LocalStoreMode::ReadWrite;
        let cloned = mode;
        assert_eq!(mode, cloned);
    }

    // ── open_rw() ──────────────────────────────────────────────

    #[tokio::test]
    async fn open_rw_with_nonexistent_path_errors() {
        let result = LocalStore::open_rw("/this/path/does/not/exist/sui-rw.sqlite").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn open_rw_with_temp_db_succeeds() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        // Create a valid SQLite DB by opening in rw mode first (SeaORM creates the file).
        let store = LocalStore::open_rw(tmp.path()).await;
        // The file exists but has no schema — this should still connect.
        assert!(store.is_ok());
    }

    #[tokio::test]
    async fn open_readonly_still_works() {
        // open() should still use read-only mode.
        let result = LocalStore::open("/nonexistent/sui-test.sqlite").await;
        assert!(result.is_err()); // read-only on nonexistent file errors
    }

    // ── open_in_memory ─────────────────────────────────────────

    #[tokio::test]
    async fn open_in_memory_succeeds() {
        let store = LocalStore::open_in_memory().await.unwrap();
        assert_eq!(store.store_dir(), "/nix/store");
    }

    #[tokio::test]
    async fn open_in_memory_with_custom_dir() {
        let store = LocalStore::open_in_memory_with_dir("/test/store").await.unwrap();
        assert_eq!(store.store_dir(), "/test/store");
    }

    #[tokio::test]
    async fn in_memory_query_all_valid_paths_empty() {
        let store = LocalStore::open_in_memory().await.unwrap();
        let paths = store.query_all_valid_paths().await.unwrap();
        assert!(paths.is_empty());
    }

    // ── register_path ──────────────────────────────────────────

        /// ── THE TWO-WRITER QUESTION, MEASURED ──────────────────────────────────
    ///
    /// This was recorded as **UNKNOWN and blocking**: sui writes
    /// `ValidPaths` / `Refs` / `DerivationOutputs` directly with zero `flock`
    /// anywhere in the workspace (verified 2026-08-07 — the only `flock`-ish
    /// hits are tatara keywords about nix lock FILES), and sui shares
    /// `/nix/store` and `db.sqlite` with CppNix. Nobody knew whether concurrent
    /// direct-arm writes CORRUPT that database or merely RACE, and the standing
    /// rule until now has been: no root-run sui on the direct arm.
    ///
    /// This is the test the plan says "does not exist". It runs against a
    /// SCRATCH store in a tempdir — never `/nix/store`, never the real
    /// `db.sqlite` — so measuring the answer cannot itself cause the damage
    /// being asked about.
    ///
    /// What it establishes is narrow and stated as such: with two independent
    /// read-write `LocalStore` handles on ONE file-backed database, writing
    /// distinct paths concurrently, does the database survive and does every
    /// write land? A `SQLITE_BUSY` error surfacing as a typed `StoreResult`
    /// error is a RACE (recoverable, and the caller can retry); a panic, a
    /// truncated database, or a silently missing row would be CORRUPTION.
    ///
    /// MEASURED 2026-08-07 on x86_64-linux: **50/50 rows present, 0 write
    /// errors.** Two genuinely concurrent writers on one file-backed scratch
    /// database neither corrupted it nor lost a row; a third fresh handle read
    /// every write back. So for THIS case the answer is "merely races, and
    /// SQLite serialises it correctly" — not corruption.
    ///
    /// TIER of the answer: this measures SQLite's own concurrency behaviour
    /// through sea-orm, on this platform, for this schema. It does NOT prove
    /// sui is safe to run root-side against a live CppNix daemon — that adds a
    /// second process, a different lock regime, and CppNix's own transaction
    /// discipline. It removes the UNKNOWN for the narrow case and leaves the
    /// broad one open, which is the difference between measuring and rounding.
    #[tokio::test]
    async fn two_writers_on_one_file_backed_store_do_not_corrupt_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db.sqlite");
        std::fs::File::create(&db_path).expect("create db file");
        let db_str = db_path.to_string_lossy().to_string();

        // Writer A creates the schema; both then hold independent handles.
        let a = LocalStore::open_rw(&db_str).await.expect("open A");
        a.create_tables().await.expect("schema");
        let b = LocalStore::open_rw(&db_str).await.expect("open B");

        let mk = |n: usize, tag: &str| PathInfo {
            path: format!("/nix/store/{}{:031}-{tag}", tag.chars().next().unwrap(), n),
            nar_hash: format!("sha256:{n:064x}"),
            nar_size: 1024 + n as i64,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 1_700_000_000,
            content_address: None,
        };

        // ── GENUINELY CONCURRENT, and the first version of this test was NOT ──
        // It alternated `a.register_path().await` and `b.register_path().await`
        // in one task, which SERIALIZES: each await completes before the next
        // begins, so the two handles never contend and the test would have
        // reported "no corruption" without ever racing. That is the vacuity
        // class this whole program is about, committed inside the measurement
        // meant to settle a blocker.
        //
        // `tokio::join!` drives both futures on the same runtime so their
        // writes actually interleave at the database.
        async fn write_all(
            store: &LocalStore,
            infos: Vec<PathInfo>,
            tag: &str,
        ) -> Vec<String> {
            let mut errs = Vec::new();
            for info in &infos {
                if let Err(e) = store.register_path(info).await {
                    errs.push(format!("{tag}: {e}"));
                }
            }
            errs
        }
        let infos_a: Vec<PathInfo> = (0..25usize).map(|n| mk(n, "aaaaaaaa")).collect();
        let infos_b: Vec<PathInfo> = (0..25usize).map(|n| mk(n, "bbbbbbbb")).collect();
        let (ea, eb) = tokio::join!(
            write_all(&a, infos_a, "aaaaaaaa"),
            write_all(&b, infos_b, "bbbbbbbb")
        );
        let mut errors: Vec<String> = Vec::new();
        errors.extend(ea);
        errors.extend(eb);

        // The database must still be READABLE through a third, fresh handle —
        // a corrupted file fails to open or fails to query, which is the
        // outcome this test exists to detect.
        let c = LocalStore::open(&db_str).await.expect(
            "the database must still open after concurrent writes; a failure \
             here is CORRUPTION, not a race",
        );

        let mut found = 0usize;
        for n in 0..25usize {
            for tag in ["aaaaaaaa", "bbbbbbbb"] {
                let sp = StorePath::from_absolute_path(&mk(n, tag).path).expect("parse");
                if c.query_path_info(&sp).await.expect("query must succeed").is_some() {
                    found += 1;
                }
            }
        }

        // The measured facts, printed so the receipt is in the run output and
        // not only in this comment.
        println!("two-writer scratch-store result: {found}/50 rows present, {} write errors", errors.len());
        for e in errors.iter().take(5) {
            println!("  err: {e}");
        }

        // Every write that reported success must be readable. A write that
        // returned Ok and then is absent is the silent-loss case, and it is
        // worse than an error.
        assert_eq!(
            found + errors.len(),
            50,
            "every write either errored or is readable; a vanished row is silent loss"
        );
    }

        /// The child half of [`two_processes_on_one_store_do_not_corrupt_it`].
    ///
    /// `#[ignore]` so the normal suite never runs it: it is only meaningful
    /// when the parent has already created the scratch database and passes its
    /// path in `SUI_TWO_PROC_DB`. Run directly it does nothing and passes.
    #[tokio::test]
    #[ignore = "child process of the two-process store test; driven by its parent"]
    async fn two_process_writer_child() {
        let Ok(db) = std::env::var("SUI_TWO_PROC_DB") else {
            return; // invoked without a parent — nothing to do
        };
        let store = LocalStore::open_rw(&db).await.expect("child: open");

        // HANDSHAKE, so overlap is proven rather than hoped. Without it the
        // parent's 25 writes can finish during process spawn + runtime start +
        // sqlite open, and the two never contend — the same vacuity the
        // single-process version of this test shipped with before it was
        // rewritten with tokio::join!.
        std::fs::write(format!("{db}.child-ready"), "1").expect("child: ready");
        let go = format!("{db}.go");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !std::path::Path::new(&go).exists() {
            assert!(std::time::Instant::now() < deadline, "child: parent never said go");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        for n in 0..25usize {
            let info = PathInfo {
                path: format!("/nix/store/c{n:031}-child"),
                nar_hash: format!("sha256:{:064x}", n + 1000),
                nar_size: 2048 + n as i64,
                references: vec![],
                deriver: None,
                signatures: vec![],
                registration_time: 1_700_000_000,
                content_address: None,
            };
            // A child write may legitimately lose a race and error; the parent
            // reconciles errors against readable rows. What must NOT happen is
            // a silent success that is absent afterwards.
            if store.register_path(&info).await.is_ok() {
                println!("CHILD_OK {n}");
            }
        }
    }

    /// ── THE TWO-PROCESS HALF, WHICH IS WHERE FILE LOCKING ACTUALLY LIVES ───
    ///
    /// `two_writers_on_one_file_backed_store_do_not_corrupt_it` (above)
    /// measured two handles inside ONE process and found 50/50, 0 errors. That
    /// narrowed the blocker but could not
    /// close it, and the reason is precise: two connections in one process
    /// share a SQLite library instance and its own mutexes. Cross-PROCESS
    /// contention is a different mechanism — POSIX advisory locks on the
    /// database file — and it is the one that matters, because the real
    /// scenario is sui and CppNix as separate programs.
    ///
    /// This spawns the test binary again as a genuine second process (the
    /// `current_exe` + `--ignored --exact` pattern) pointed at the same scratch
    /// database, and writes concurrently from both.
    ///
    /// STILL A SCRATCH STORE — never `/nix/store`, never the real
    /// `db.sqlite`. And still NOT the full question: the child here is sui, not
    /// CppNix, so this measures sui-vs-sui across processes. sui-vs-CppNix adds
    /// CppNix's own transaction discipline and its daemon's locking, which no
    /// test in this repo can stand in for.
    ///
    /// MEASURED 2026-08-07 on x86_64-linux, with overlap PROVEN by the
    /// handshake below: **parent 25/25 present (0 errors), child 25/25 present
    /// (25 reported ok), child exit 0.** Cross-process writes to one scratch
    /// database neither corrupted it nor lost a row.
    ///
    /// RED-RUN RECEIPT: making the child claim success for row 7 without
    /// writing it turns this red with
    ///   `left: 24, right: 25 — every child write that reported success must be
    ///   readable; a vanished row is silent loss`
    /// so the assertion detects exactly the failure it names, rather than
    /// passing because nothing ever went wrong.
    #[tokio::test]
    async fn two_processes_on_one_store_do_not_corrupt_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db.sqlite");
        std::fs::File::create(&db_path).expect("create db file");
        let db_str = db_path.to_string_lossy().to_string();

        // Parent creates the schema before the child opens it.
        let parent = LocalStore::open_rw(&db_str).await.expect("parent open");
        parent.create_tables().await.expect("schema");

        let exe = std::env::current_exe().expect("current_exe");
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "local::tests::two_process_writer_child",
                "--ignored",
                "--nocapture",
            ])
            .env("SUI_TWO_PROC_DB", &db_str)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child writer");

        // Wait for the child to exist AND have the database open, then
        // release both sides together. Bounded, so a child that never starts
        // fails the test loudly instead of hanging it.
        let ready = format!("{db_str}.child-ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !std::path::Path::new(&ready).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "child never signalled ready; the test would otherwise have \
                 measured a race that did not happen"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::write(format!("{db_str}.go"), "1").expect("go");

        // Parent writes its own 25 while the child writes its 25.
        let mut parent_errors = 0usize;
        for n in 0..25usize {
            let info = PathInfo {
                path: format!("/nix/store/p{n:031}-parent"),
                nar_hash: format!("sha256:{n:064x}"),
                nar_size: 1024 + n as i64,
                references: vec![],
                deriver: None,
                signatures: vec![],
                registration_time: 1_700_000_000,
                content_address: None,
            };
            if parent.register_path(&info).await.is_err() {
                parent_errors += 1;
            }
        }

        let out = child.wait_with_output().expect("child exit");
        let child_ok = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with("CHILD_OK"))
            .count();

        // A third, fresh handle must still open and read the database. Failure
        // here is CORRUPTION — the outcome this whole test exists to detect.
        let reader = LocalStore::open(&db_str).await.expect(
            "the database must still open after cross-process writes; failure \
             here is corruption, not a race",
        );

        let mut parent_found = 0usize;
        for n in 0..25usize {
            let sp = StorePath::from_absolute_path(&format!("/nix/store/p{n:031}-parent"))
                .expect("parse");
            if reader.query_path_info(&sp).await.expect("query").is_some() {
                parent_found += 1;
            }
        }
        let mut child_found = 0usize;
        for n in 0..25usize {
            let sp = StorePath::from_absolute_path(&format!("/nix/store/c{n:031}-child"))
                .expect("parse");
            if reader.query_path_info(&sp).await.expect("query").is_some() {
                child_found += 1;
            }
        }

        println!(
            "two-PROCESS scratch-store result: parent {parent_found}/25 present \
             ({parent_errors} errors), child {child_found}/25 present \
             ({child_ok} reported ok), child exit {}",
            out.status
        );

        // The invariant is NOT "everything succeeded" — a cross-process write
        // may legitimately lose a race and say so. It is that a write which
        // REPORTED SUCCESS is readable afterwards. Silent loss is the failure
        // that would make sui unsafe beside CppNix.
        assert_eq!(
            child_found, child_ok,
            "every child write that reported success must be readable; a \
             vanished row is silent loss"
        );
        assert_eq!(
            parent_found + parent_errors,
            25,
            "every parent write either errored or is readable"
        );
    }

    #[tokio::test]
    async fn register_path_simple_no_references() {
        let store = LocalStore::open_in_memory().await.unwrap();

        let info = PathInfo {
            path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello".to_string(),
            nar_hash: nar_hash("deadbeef"),
            nar_size: 1024,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 1700000000,
            content_address: None,
        };

        store.register_path(&info).await.unwrap();

        // Verify via query_path_info.
        let sp = StorePath::from_absolute_path(&info.path).unwrap();
        let queried = store.query_path_info(&sp).await.unwrap().unwrap();
        assert_eq!(queried.path, info.path);
        assert_eq!(queried.nar_hash, info.nar_hash);
        assert_eq!(queried.nar_size, 1024);
        assert!(queried.references.is_empty());
    }

    /// The bulk read agrees with the per-path read for every path, and sees
    /// a repaired reference.
    #[tokio::test]
    async fn path_digests_match_query_path_info_and_see_a_repair() {
        let store = LocalStore::open_in_memory().await.unwrap();
        let info = |path: &str, refs: Vec<String>| PathInfo {
            path: path.to_string(),
            nar_hash: nar_hash("aaa"),
            nar_size: 1,
            references: refs,
            deriver: None,
            signatures: vec![],
            registration_time: 1,
            content_address: None,
        };
        let dep = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-rust-std";
        let tool = "/nix/store/dddddddddddddddddddddddddddddddd-rust-stable";
        store.register_path(&info(dep, vec![])).await.unwrap();
        store.register_path(&info(tool, vec![])).await.unwrap();
        let read = || async {
            let mut rows = store.path_digests().await.unwrap();
            rows.sort();
            rows
        };
        assert_eq!(
            read().await,
            vec![
                (dep.to_string(), nar_hash("aaa"), vec![]),
                (tool.to_string(), nar_hash("aaa"), vec![]),
            ]
        );
        store.add_missing_references(tool, &[dep.to_string()], false).await.unwrap();
        let rows = read().await;
        assert_eq!(rows[1].2, vec![dep.to_string()]);
        for (path, hash, refs) in rows {
            let q = store.query_path_info(&StorePath::from_absolute_path(&path).unwrap()).await.unwrap().unwrap();
            assert_eq!((q.nar_hash, q.references), (hash, refs));
        }
    }

    #[tokio::test]
    async fn the_bounded_reads_agree_with_the_bulk_read() {
        let store = LocalStore::open_in_memory().await.unwrap();
        assert_eq!(store.max_path_id().await.unwrap(), 0);
        let info = |path: &str, refs: Vec<String>| PathInfo {
            path: path.to_string(),
            nar_hash: nar_hash("aaa"),
            nar_size: 1,
            references: refs,
            deriver: None,
            signatures: vec![],
            registration_time: 1,
            content_address: None,
        };
        let dep = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-rust-std";
        let near = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbc-other";
        let tool = "/nix/store/dddddddddddddddddddddddddddddddd-rust-stable";
        store.register_path(&info(dep, vec![])).await.unwrap();
        store.register_path(&info(near, vec![])).await.unwrap();
        store.register_path(&info(tool, vec![dep.to_string()])).await.unwrap();

        let all = store.paths_after(0, 10).await.unwrap();
        assert_eq!(all.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(), [dep, near, tool]);
        assert_eq!(store.max_path_id().await.unwrap(), all[2].0);
        assert_eq!(store.paths_after(all[0].0, 1).await.unwrap(), vec![all[1].clone()]);
        assert!(store.paths_after(all[2].0, 10).await.unwrap().is_empty());

        assert_eq!(store.path_of_hash("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").await.unwrap().as_deref(), Some(dep));
        assert_eq!(store.path_of_hash("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbd").await.unwrap(), None);

        let bulk = store.path_digests().await.unwrap();
        let mut some = store
            .path_digests_of(&["dddddddddddddddddddddddddddddddd".into(), "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(), "zzzz".into()])
            .await
            .unwrap();
        some.sort();
        let mut want: Vec<_> = bulk.into_iter().filter(|(p, _, _)| p != near).collect();
        want.sort();
        assert_eq!(some, want);
        assert!(store.path_digests_of(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn register_path_with_two_references() {
        let store = LocalStore::open_in_memory().await.unwrap();

        // Register the referenced paths first.
        let ref1 = PathInfo {
            path: "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep1".to_string(),
            nar_hash: nar_hash("aaa"),
            nar_size: 100,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 100,
            content_address: None,
        };
        let ref2 = PathInfo {
            path: "/nix/store/cccccccccccccccccccccccccccccccc-dep2".to_string(),
            nar_hash: nar_hash("bbb"),
            nar_size: 200,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 100,
            content_address: None,
        };
        store.register_path(&ref1).await.unwrap();
        store.register_path(&ref2).await.unwrap();

        // Register the main path with references.
        let main_info = PathInfo {
            path: "/nix/store/dddddddddddddddddddddddddddddddd-main".to_string(),
            nar_hash: nar_hash("ccc"),
            nar_size: 500,
            references: vec![ref1.path.clone(), ref2.path.clone()],
            deriver: None,
            signatures: vec![],
            registration_time: 200,
            content_address: None,
        };
        store.register_path(&main_info).await.unwrap();

        // Verify references are stored.
        let sp = StorePath::from_absolute_path(&main_info.path).unwrap();
        let queried = store.query_path_info(&sp).await.unwrap().unwrap();
        assert_eq!(queried.references.len(), 2);
        assert!(queried.references.contains(&ref1.path));
        assert!(queried.references.contains(&ref2.path));
    }

    #[tokio::test]
    async fn register_path_and_verify_via_query() {
        let store = LocalStore::open_in_memory().await.unwrap();

        // Use valid Nix base32 chars (no 'e', 'o', 't', 'u').
        let info = PathInfo {
            path: "/nix/store/11111111111111111111111111111111-pkg".to_string(),
            nar_hash: nar_hash("123456"),
            nar_size: 2048,
            references: vec![],
            deriver: None,
            signatures: vec!["key1:sig1".to_string(), "key2:sig2".to_string()],
            registration_time: 1700000000,
            content_address: Some("fixed:out:r:sha256:abc".to_string()),
        };
        store.register_path(&info).await.unwrap();

        // Verify is_valid_path.
        let sp = StorePath::from_absolute_path(&info.path).unwrap();
        assert!(store.is_valid_path(&sp).await.unwrap());

        // Verify query_path_info returns the full info.
        let queried = store.query_path_info(&sp).await.unwrap().unwrap();
        assert_eq!(queried.nar_size, 2048);
        assert_eq!(queried.signatures.len(), 2);
        assert_eq!(queried.content_address, Some("fixed:out:r:sha256:abc".to_string()));
    }

    #[tokio::test]
    async fn register_path_duplicate_returns_error() {
        let store = LocalStore::open_in_memory().await.unwrap();

        let info = PathInfo {
            path: "/nix/store/ffffffffffffffffffffffffffffffff-duplicate".to_string(),
            nar_hash: nar_hash("dup"),
            nar_size: 100,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 100,
            content_address: None,
        };

        // First registration should succeed.
        store.register_path(&info).await.unwrap();

        // Second registration should error (unique constraint on path).
        let result = store.register_path(&info).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn register_path_with_deriver_drv() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let out = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-hello";
        let dev = "/nix/store/iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii-hello-dev";
        let drv_name = "gggggggggggggggggggggggggggggggg-hello.drv";
        std::fs::write(
            dir.path().join(drv_name),
            format!(r#"Derive([("dev","{dev}","",""),("out","{out}","","")],[],[],"aarch64-darwin","/bin/sh",[],[])"#),
        )
        .unwrap();

        let drv_info = PathInfo {
            path: format!("/nix/store/{drv_name}"),
            nar_hash: nar_hash("drv"),
            nar_size: 500,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 100,
            content_address: None,
        };
        store.register_path(&drv_info).await.unwrap();

        let out_info = PathInfo {
            path: out.to_string(),
            nar_hash: nar_hash("out"),
            nar_size: 1000,
            references: vec![],
            deriver: Some(drv_info.path.clone()),
            signatures: vec![],
            registration_time: 200,
            content_address: None,
        };
        store.register_path(&out_info).await.unwrap();

        let sp = StorePath::from_absolute_path(&out_info.path).unwrap();
        let queried = store.query_path_info(&sp).await.unwrap().unwrap();
        assert_eq!(queried.deriver, Some(drv_info.path.clone()));

        let drv_row = store.find_by_path(&drv_info.path).await.unwrap().unwrap();
        let mut rows: Vec<(String, String)> = derivation_output::Entity::find()
            .filter(derivation_output::Column::Drv.eq(drv_row.id))
            .all(&store.db)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.path))
            .collect();
        rows.sort();
        assert_eq!(rows, vec![("dev".to_string(), dev.to_string()), ("out".to_string(), out.to_string())]);
    }

    #[tokio::test]
    async fn repair_registers_the_outputs_of_a_drv_recorded_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let out = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-hello";
        let drv_name = "gggggggggggggggggggggggggggggggg-hello.drv";
        std::fs::write(
            dir.path().join(drv_name),
            format!(r#"Derive([("out","{out}","","")],[],[],"aarch64-darwin","/bin/sh",[],[])"#),
        )
        .unwrap();
        let drv_path = format!("/nix/store/{drv_name}");
        valid_path::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            path: Set(drv_path.clone()),
            hash: Set(nar_hash("drv")),
            registration_time: Set(1),
            deriver: Set(None),
            nar_size: Set(Some(1)),
            ultimate: Set(Some(0)),
            sigs: Set(None),
            ca: Set(None),
        }
        .insert(&store.db)
        .await
        .unwrap();

        assert_eq!(store.repair_derivation_outputs(true).await.unwrap(), vec![drv_path.clone()]);
        assert_eq!(store.repair_derivation_outputs(false).await.unwrap(), vec![drv_path]);
        assert!(store.repair_derivation_outputs(false).await.unwrap().is_empty());
    }

    #[test]
    fn root_links_follow_cppnix_direct_indirect_and_regular_file_roots() {
        let state = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let gc = state.path().join("gcroots");
        std::fs::create_dir_all(gc.join("auto")).unwrap();
        std::os::unix::fs::symlink("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a/bin/x", gc.join("direct")).unwrap();
        let result = home.path().join("result");
        std::os::unix::fs::symlink("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b", &result).unwrap();
        std::os::unix::fs::symlink(&result, gc.join("auto/h")).unwrap();
        std::fs::write(gc.join("cccccccccccccccccccccccccccccccc-c"), b"").unwrap();
        std::os::unix::fs::symlink(home.path().join("gone"), gc.join("auto/stale")).unwrap();
        let links = find_root_links(state.path(), "/nix/store");
        let mut expected = vec![
                (gc.join("cccccccccccccccccccccccccccccccc-c").to_string_lossy().into_owned(), "/nix/store/cccccccccccccccccccccccccccccccc-c".to_string()),
                (gc.join("direct").to_string_lossy().into_owned(), "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a".to_string()),
                (result.to_string_lossy().into_owned(), "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-b".to_string()),
        ];
        expected.sort();
        assert_eq!(links, expected);
        std::fs::create_dir_all(state.path().join("temproots")).unwrap();
        std::fs::write(state.path().join("temproots/42"), b"/nix/store/dddddddddddddddddddddddddddddddd-d\0").unwrap();
        std::fs::write(state.path().join("temproots/43"), b"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-e\0").unwrap();
        let held = std::fs::File::open(state.path().join("temproots/42")).unwrap();
        held.lock_shared().unwrap();
        assert_eq!(
            find_temp_roots(state.path(), "/nix/store"),
            vec![("{temp:42}".to_string(), "/nix/store/dddddddddddddddddddddddddddddddd-d".to_string())]
        );
        drop(held);
        assert_eq!(
            store_paths_in("A=/nix/store/abc-x/bin:/nix/store/def-y\0/nix/store/", "/nix/store"),
            vec!["/nix/store/abc-x".to_string(), "/nix/store/def-y".to_string()]
        );
    }

    #[tokio::test]
    async fn derivation_queries_read_the_registered_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let out = "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-hello";
        let dev = "/nix/store/iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii-hello-dev";
        let drv_name = "gggggggggggggggggggggggggggggggg-hello.drv";
        std::fs::write(
            dir.path().join(drv_name),
            format!(r#"Derive([("dev","{dev}","",""),("out","{out}","","")],[],[],"aarch64-darwin","/bin/sh",[],[])"#),
        )
        .unwrap();
        let drv_path = format!("/nix/store/{drv_name}");
        store.register_path(&PathInfo::new(&drv_path, nar_hash("00"))).await.unwrap();
        store.register_path(&PathInfo::new(out, nar_hash("00"))).await.unwrap();
        let drv = StorePath::from_absolute_path(&drv_path).unwrap();
        assert_eq!(
            store.query_derivation_output_map(&drv).await.unwrap(),
            Some(vec![("dev".to_string(), dev.to_string()), ("out".to_string(), out.to_string())])
        );
        let absent = StorePath::from_absolute_path("/nix/store/ffffffffffffffffffffffffffffffff-x.drv").unwrap();
        assert_eq!(store.query_derivation_output_map(&absent).await.unwrap(), None);
        let out_sp = StorePath::from_absolute_path(out).unwrap();
        assert_eq!(store.query_valid_derivers(&out_sp).await.unwrap(), vec![drv_path.clone()]);
        let lib = "/nix/store/jjjjjjjjjjjjjjjjjjjjjjjjjjjjjjjj-lib";
        store.register_path(&PathInfo { references: vec![out.to_string(), lib.to_string()], ..PathInfo::new(lib, nar_hash("00")) }).await.unwrap();
        let referrers: Vec<String> = store.query_referrers(&out_sp).await.unwrap().iter().map(StorePath::to_absolute_path).collect();
        assert_eq!(referrers, vec![lib.to_string()]);
        assert_eq!(
            store.query_path_from_hash_part("hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh").await.unwrap().as_deref(),
            Some(out)
        );
        assert_eq!(store.query_path_from_hash_part("hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh0").await.unwrap(), None);
        store.add_signatures(&out_sp, &["k:b".into(), "k:a".into()]).await.unwrap();
        store.add_signatures(&out_sp, &["k:a".into()]).await.unwrap();
        assert_eq!(store.query_path_info(&out_sp).await.unwrap().unwrap().signatures, vec!["k:a", "k:b"]);
        assert!(store.add_signatures(&absent, &["k:a".into()]).await.is_err());
    }

    #[tokio::test]
    async fn register_path_refuses_a_nar_hash_cppnix_could_not_read_and_its_sibling_registers() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let bare = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-bare";
        let short = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-short";
        let good = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-good";
        for (path, hash) in [(bare, "ab".repeat(32)), (short, "sha256:deadbeef".to_string())] {
            let refused = store.register_path(&PathInfo::new(path, hash.clone())).await;
            assert!(matches!(&refused, Err(StoreError::InvalidNarHash { path: p, .. }) if p == path), "{hash}: {refused:?}");
            let sp = StorePath::from_absolute_path(path).unwrap();
            assert!(!store.is_valid_path(&sp).await.unwrap(), "{path} left a row behind");
        }
        let canonical = format!("sha256:{}", "ab".repeat(32));
        store.register_path(&PathInfo::new(good, canonical.clone())).await.unwrap();
        let sp = StorePath::from_absolute_path(good).unwrap();
        assert_eq!(store.query_path_info(&sp).await.unwrap().unwrap().nar_hash, canonical);
    }

    #[tokio::test]
    async fn a_refused_nar_hash_unpacks_nothing_into_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let mut nar = Vec::new();
        sui_compat::nar::NarWriter::write(&mut nar, &sui_compat::nar::NarNode::Regular { executable: false, contents: b"z".to_vec() })
            .unwrap();
        let name = "0123456789abcdfghijklmnpqrsvwxyz-z";
        let info = PathInfo { nar_size: nar.len() as i64, ..PathInfo::new(format!("/nix/store/{name}"), "ab".repeat(32)) };
        assert!(matches!(store.add_nar_at(&info, &nar).await, Err(StoreError::InvalidNarHash { .. })));
        assert!(!dir.path().join(name).exists());
    }

    #[tokio::test]
    async fn every_prefixed_nar_hash_is_written_in_the_form_cppnix_writes() {
        use sui_compat::hash::{HashAlgorithm, NixHash};
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-z";
        let hash = NixHash::of(HashAlgorithm::Sha256, b"z");
        store.register_path(&PathInfo::new(path, format!("sha256:{}", hash.to_nix32()))).await.unwrap();
        let sp = StorePath::from_absolute_path(path).unwrap();
        assert_eq!(store.query_path_info(&sp).await.unwrap().unwrap().nar_hash, format!("sha256:{}", hash.to_hex()));
    }

    #[tokio::test]
    async fn add_to_store_nar_checks_the_declared_hash_size_and_content_address() {
        use sui_compat::hash::{HashAlgorithm, NixHash};
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let mut nar = Vec::new();
        sui_compat::nar::NarWriter::write(&mut nar, &sui_compat::nar::NarNode::Regular { executable: false, contents: b"z".to_vec() })
            .unwrap();
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-z";
        let good = PathInfo {
            nar_size: nar.len() as i64,
            ..PathInfo::new(path, format!("sha256:{}", NixHash::of(HashAlgorithm::Sha256, &nar).to_nix32()))
        };
        let wrong_hash = PathInfo { nar_hash: format!("sha256:{}", hex_encode(&[0; 32])), ..good.clone() };
        assert!(matches!(store.add_to_store_nar(&wrong_hash, &nar, false).await, Err(StoreError::NarHashMismatch { .. })));
        let wrong_size = PathInfo { nar_size: 1, ..good.clone() };
        assert!(store.add_to_store_nar(&wrong_size, &nar, false).await.is_err());
        let wrong_ca = PathInfo {
            content_address: Some(format!("fixed:sha256:{}", NixHash::of(HashAlgorithm::Sha256, b"other").to_nix32())),
            ..good.clone()
        };
        assert!(store.add_to_store_nar(&wrong_ca, &nar, false).await.is_err());
        let right_ca = PathInfo {
            content_address: Some(format!("fixed:sha256:{}", NixHash::of(HashAlgorithm::Sha256, b"z").to_nix32())),
            ..good.clone()
        };
        store.add_to_store_nar(&right_ca, &nar, false).await.unwrap();
        store.add_to_store_nar(&good, &nar, false).await.unwrap();
        assert_eq!(std::fs::read(dir.path().join("0123456789abcdfghijklmnpqrsvwxyz-z")).unwrap(), b"z");
    }

    #[tokio::test]
    async fn adding_a_path_that_is_already_valid_returns_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let node = sui_compat::nar::NarNode::Regular { executable: false, contents: b"hi".to_vec() };
        let mut nar = Vec::new();
        sui_compat::nar::NarWriter::write(&mut nar, &node).unwrap();
        let first = store.add_to_store("src", &nar, &[]).await.unwrap();
        let second = store.add_to_store("src", &nar, &[]).await.unwrap();
        assert_eq!(first.path, second.path);
    }

    #[tokio::test]
    async fn a_path_with_an_unknown_reference_leaves_no_row() {
        let store = LocalStore::open_in_memory().await.unwrap();
        let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-curl-dev";
        let mut info = PathInfo::new(path, nar_hash("c"));
        info.references = vec![path.to_string(), "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2-nghttp2-lib".to_string()];
        assert!(store.register_path(&info).await.is_err());
        assert!(store.find_by_path(path).await.unwrap().is_none());

        info.references = vec![path.to_string()];
        store.register_path(&info).await.unwrap();
        let sp = StorePath::from_absolute_path(path).unwrap();
        assert_eq!(store.query_path_info(&sp).await.unwrap().unwrap().references, vec![path.to_string()]);
    }

    #[tokio::test]
    async fn a_drv_whose_file_is_absent_is_not_registered_without_its_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(dir.path().to_str().unwrap()).await.unwrap();
        let info = PathInfo {
            path: "/nix/store/gggggggggggggggggggggggggggggggg-absent.drv".to_string(),
            nar_hash: nar_hash("drv"),
            nar_size: 1,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 1,
            content_address: None,
        };
        assert!(store.register_path(&info).await.is_err());
        assert!(store.find_by_path(&info.path).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn register_path_query_all_returns_registered() {
        let store = LocalStore::open_in_memory().await.unwrap();

        let info1 = PathInfo {
            path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-alpha".to_string(),
            nar_hash: nar_hash("a"),
            nar_size: 10,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 1,
            content_address: None,
        };
        let info2 = PathInfo {
            path: "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-beta".to_string(),
            nar_hash: nar_hash("b"),
            nar_size: 20,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 2,
            content_address: None,
        };

        store.register_path(&info1).await.unwrap();
        store.register_path(&info2).await.unwrap();

        let all = store.query_all_valid_paths().await.unwrap();
        assert_eq!(all.len(), 2);
    }

    // ── add_to_store ───────────────────────────────────────────

    #[tokio::test]
    async fn add_to_store_registers_and_unpacks() {
        use std::os::unix::fs::PermissionsExt;
        use sui_compat::nar::{NarNode, NarWriter};

        let tmp_dir = tempfile::tempdir().unwrap();
        // Ensure the store directory is writable.
        std::fs::set_permissions(
            tmp_dir.path(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let store_dir = tmp_dir.path().to_str().unwrap();
        let store = LocalStore::open_in_memory_with_dir(store_dir).await.unwrap();

        // Create a NAR archive for a simple file.
        let node = NarNode::Regular {
            executable: false,
            contents: b"hello store".to_vec(),
        };
        let mut nar_data = Vec::new();
        NarWriter::write(&mut nar_data, &node).unwrap();

        let info = store.add_to_store("test-pkg", &nar_data, &[]).await.unwrap();

        // Verify the path was registered.
        assert!(info.path.contains("test-pkg"));
        assert!(info.nar_hash.starts_with("sha256:"));
        assert_eq!(info.nar_size, nar_data.len() as i64);

        // Verify the file was unpacked to the store directory.
        let basename = info.path.strip_prefix(&format!("{store_dir}/")).unwrap();
        let unpacked_path = tmp_dir.path().join(basename);
        assert!(unpacked_path.exists());
    }

    #[tokio::test]
    async fn add_nar_at_lands_at_the_input_addressed_path_it_was_given() {
        use sui_compat::nar::{NarNode, NarWriter};

        let tmp_dir = tempfile::tempdir().unwrap();
        let store_dir = tmp_dir.path().to_str().unwrap();
        let store = LocalStore::open_in_memory_with_dir(store_dir).await.unwrap();
        let mut nar_data = Vec::new();
        NarWriter::write(&mut nar_data, &NarNode::Regular { executable: false, contents: b"dev".to_vec() }).unwrap();
        let wanted = format!("{store_dir}/6ri3h0vsjx535glqdjiskjbb1kvmnbrw-bash-5.3p3-dev");
        std::fs::write(&wanted, b"stale").unwrap();

        let info = PathInfo::new(&wanted, nar_hash("00"));
        store.add_nar_at(&info, &nar_data).await.unwrap();

        assert_eq!(std::fs::read(&wanted).unwrap(), b"dev");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn writers_adding_one_path_at_once_all_succeed_and_register_it_once() {
        use sui_compat::content_address::ContentAddressMethod;
        use sui_compat::hash::{HashAlgorithm, NixHash};
        use sui_compat::nar::{NarNode, NarWriter};

        let tmp_dir = tempfile::tempdir().unwrap();
        let store_dir = tmp_dir.path().to_str().unwrap().to_string();
        let store = std::sync::Arc::new(LocalStore::open_in_memory_with_dir(&store_dir).await.unwrap());
        let mut nar = Vec::new();
        NarWriter::write(&mut nar, &NarNode::Regular { executable: false, contents: b"same source".to_vec() }).unwrap();

        let dumps: Vec<_> = (0..24)
            .map(|_| {
                let (store, nar) = (store.clone(), nar.clone());
                tokio::spawn(async move {
                    store
                        .add_to_store_from_dump("src", &nar, &ContentAddressMethod::Recursive, HashAlgorithm::Sha256, &[], false)
                        .await
                })
            })
            .collect();
        let mut paths = std::collections::BTreeSet::new();
        for d in dumps {
            paths.insert(d.await.unwrap().expect("every concurrent add of one path succeeds").path);
        }
        assert_eq!(paths.len(), 1);
        let path = paths.into_iter().next().unwrap();

        let iap = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-iap".to_string();
        let info = PathInfo {
            nar_size: nar.len() as i64,
            ..PathInfo::new(&iap, format!("sha256:{}", NixHash::of(HashAlgorithm::Sha256, &nar).to_nix32()))
        };
        let nars: Vec<_> = (0..24)
            .map(|i| {
                let (store, nar, info) = (store.clone(), nar.clone(), info.clone());
                tokio::spawn(async move { store.add_to_store_nar(&info, &nar, i % 3 == 0).await })
            })
            .collect();
        for n in nars {
            n.await.unwrap().expect("every concurrent add or repair of one path succeeds");
        }

        for (p, on_disk) in [(&path, path.clone()), (&iap, format!("{store_dir}/0123456789abcdfghijklmnpqrsvwxyz-iap"))] {
            let rows = valid_path::Entity::find().filter(valid_path::Column::Path.eq(p.as_str())).all(&store.db).await.unwrap();
            assert_eq!(rows.len(), 1, "{p} registered once");
            assert_eq!(std::fs::read(on_disk).unwrap(), b"same source");
        }
        let leftover: Vec<_> = std::fs::read_dir(&store_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".lock"))
            .collect();
        assert!(leftover.is_empty(), "no lock file stays behind: {leftover:?}");
    }

    #[tokio::test]
    async fn every_ingestion_method_lands_at_its_content_address() {
        use sui_compat::content_address::{make_fixed_output_path_from_ca, ContentAddressMethod};
        use sui_compat::hash::{HashAlgorithm, NixHash};

        let tmp_dir = tempfile::tempdir().unwrap();
        let store_dir = tmp_dir.path().to_str().unwrap();
        let store = LocalStore::open_in_memory_with_dir(store_dir).await.unwrap();
        for (method, algo, prefix) in [
            (ContentAddressMethod::Text, HashAlgorithm::Sha256, "text:sha256:"),
            (ContentAddressMethod::Flat, HashAlgorithm::Sha1, "fixed:sha1:"),
            (ContentAddressMethod::Flat, HashAlgorithm::Md5, "fixed:md5:"),
            (ContentAddressMethod::Flat, HashAlgorithm::Sha512, "fixed:sha512:"),
        ] {
            let info = store.add_to_store_from_dump("y", b"y", &method, algo, &[], false).await.unwrap();
            let expected = make_fixed_output_path_from_ca(store_dir, &method, &NixHash::of(algo, b"y"), &[], "y").unwrap();
            assert_eq!(info.path, expected);
            assert_eq!(std::fs::read(&info.path).unwrap(), b"y");
            assert!(info.content_address.as_deref().unwrap().starts_with(prefix));
            let again = store.add_to_store_from_dump("y", b"y", &method, algo, &[], false).await.unwrap();
            assert_eq!(again.path, info.path);
        }
        let flat_with_refs = store
            .add_to_store_from_dump("y", b"y", &ContentAddressMethod::Flat, HashAlgorithm::Sha256, &["/x".into()], false)
            .await;
        assert!(flat_with_refs.is_err());
    }

    #[tokio::test]
    async fn a_recursive_non_sha256_dump_hashes_the_nar_under_that_algorithm() {
        use sui_compat::content_address::ContentAddressMethod;
        use sui_compat::hash::HashAlgorithm;
        use sui_compat::nar::{NarNode, NarWriter};

        let tmp_dir = tempfile::tempdir().unwrap();
        let store_dir = tmp_dir.path().to_str().unwrap();
        let store = LocalStore::open_in_memory_with_dir(store_dir).await.unwrap();
        let mut nar = Vec::new();
        NarWriter::write(&mut nar, &NarNode::Regular { executable: true, contents: b"x".to_vec() }).unwrap();
        let info = store
            .add_to_store_from_dump("x", &nar, &ContentAddressMethod::Recursive, HashAlgorithm::Sha512, &[], false)
            .await
            .unwrap();
        assert_eq!(
            info.path,
            sui_compat::store_path::make_fixed_output_path_in(store_dir, "r:", "sha512", &hex_encode(&HashAlgorithm::Sha512.digest(&nar)), "x")
        );
        assert_eq!(info.nar_size, nar.len() as i64);
    }

    // ── hex_encode helper ──────────────────────────────────────

    #[test]
    fn hex_encode_empty() {
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn hex_encode_single_byte() {
        assert_eq!(hex_encode(&[0xff]), "ff");
        assert_eq!(hex_encode(&[0x00]), "00");
        assert_eq!(hex_encode(&[0x0a]), "0a");
    }

    #[test]
    fn hex_encode_multiple_bytes() {
        assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    }

    // ── GC tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn gc_on_empty_store_deletes_nothing() {
        let store = LocalStore::open_in_memory().await.unwrap();
        let result = store
            .collect_garbage(&crate::traits::GcOptions::default())
            .await
            .unwrap();
        assert_eq!(result.paths_deleted, 0);
        assert_eq!(result.bytes_freed, 0);
    }

    #[tokio::test]
    async fn gc_result_display() {
        let result = crate::traits::GcResult {
            paths_deleted: 5,
            bytes_freed: 1024,
        };
        assert_eq!(result.to_string(), "GC: 5 paths deleted, 1024 bytes freed");
    }

    // ── Verify tests ────────────────────────────────────────────

    #[tokio::test]
    async fn verify_empty_store_succeeds() {
        let store = LocalStore::open_in_memory().await.unwrap();
        let result = store.verify_store().await.unwrap();
        assert_eq!(result.total_checked, 0);
        assert_eq!(result.valid_count, 0);
        assert!(result.corrupt.is_empty());
    }

    #[tokio::test]
    async fn verify_result_display() {
        let result = crate::traits::VerifyResult {
            total_checked: 10,
            valid_count: 8,
            corrupt: vec![
                crate::traits::CorruptPath {
                    path: "/nix/store/abc-hello".to_string(),
                    expected_hash: "sha256:aaa".to_string(),
                    actual_hash: "sha256:bbb".to_string(),
                },
            ],
        };
        assert_eq!(result.to_string(), "Verify: 10 checked, 8 valid, 1 corrupt");
    }

    // ── verify with temp store dir ─────────────────────────────

    #[tokio::test]
    async fn verify_detects_valid_path() {
        // verify_store iterates all valid paths via query_all_valid_paths,
        // which parses paths using StorePath::from_absolute_path (requires
        // /nix/store/ prefix). Since we can't write to /nix/store in tests,
        // we register a real-looking store path pointing to a temp dir entry,
        // but the verify will see it as missing (not in /nix/store on disk).
        //
        // The core logic is already exercised by the empty and missing-path
        // tests above. This test validates the verify-store method returns
        // results for registered paths.
        let store = LocalStore::open_in_memory().await.unwrap();

        // Register a path with the real hash format.
        let fake_info = PathInfo {
            path: "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-verify-test".to_string(),
            nar_hash: nar_hash("1234"),
            nar_size: 50,
            ..PathInfo::default()
        };
        store.register_path(&fake_info).await.unwrap();

        let result = store.verify_store().await.unwrap();
        assert_eq!(result.total_checked, 1);
        // Path doesn't exist on disk, so it's counted as corrupt.
        assert_eq!(result.corrupt.len(), 1);
        assert!(result.corrupt[0].actual_hash.contains("missing"));
    }

    #[tokio::test]
    async fn verify_detects_missing_path() {
        // Use /nix/store as store dir so StorePath::from_absolute_path works,
        // but the path itself doesn't exist on disk (triggering "missing").
        let store = LocalStore::open_in_memory().await.unwrap();

        // Register a valid-looking store path that doesn't exist on disk.
        let fake_info = PathInfo {
            path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ghost-pkg".to_string(),
            nar_hash: nar_hash("0000"),
            nar_size: 100,
            ..PathInfo::default()
        };
        store.register_path(&fake_info).await.unwrap();

        let result = store.verify_store().await.unwrap();
        assert_eq!(result.total_checked, 1);
        assert_eq!(result.valid_count, 0);
        assert_eq!(result.corrupt.len(), 1);
        assert!(result.corrupt[0].actual_hash.contains("missing"));
    }

    // ── delete_path tests ──────────────────────────────────────

    #[tokio::test]
    async fn delete_path_removes_from_db() {
        // Use in-memory store with /nix/store dir.
        // We can't write to /nix/store in tests, so we test the DB removal
        // only. The path won't exist on disk (delete_path handles that).
        let store = LocalStore::open_in_memory().await.unwrap();

        // Register a fake path in the DB.
        let fake_info = PathInfo {
            path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-delete-test".to_string(),
            nar_hash: nar_hash("deadbeef"),
            nar_size: 42,
            ..PathInfo::default()
        };
        store.register_path(&fake_info).await.unwrap();

        let sp = StorePath::from_absolute_path(&fake_info.path).unwrap();
        assert!(store.is_valid_path(&sp).await.unwrap());

        let freed = store.delete_path(&sp).await.unwrap();
        // Path doesn't exist on disk so freed is 0.
        assert_eq!(freed, 0);
        // But it should be gone from the DB.
        assert!(!store.is_valid_path(&sp).await.unwrap());
    }

    #[tokio::test]
    async fn a_named_delete_takes_dead_referrers_first_and_refuses_a_live_path() {
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("nix/store");
        let roots = tmp.path().join("nix/var/nix/gcroots");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::create_dir_all(&roots).unwrap();
        let store = LocalStore::open_in_memory_with_dir(store_dir.to_str().unwrap()).await.unwrap();
        let path = |h: char, name: &str| format!("{}/{}-{name}", store_dir.display(), h.to_string().repeat(32));
        let (dead, referrer, live) = (path('a', "dead"), path('b', "refers-to-dead"), path('c', "rooted"));
        for (p, refs) in [(&dead, vec![]), (&referrer, vec![dead.clone()]), (&live, vec![])] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(Path::new(p).join("payload"), vec![0u8; 1000]).unwrap();
            let info = PathInfo { path: p.clone(), nar_hash: nar_hash("00"), references: refs, ..PathInfo::default() };
            store.register_path(&info).await.unwrap();
        }
        std::os::unix::fs::symlink(&live, roots.join("keep")).unwrap();

        let refused = store.delete_specific(std::slice::from_ref(&live), false).await.unwrap_err();
        assert!(refused.to_string().starts_with(&format!("Cannot delete path '{live}' since it is still alive")), "{refused}");
        assert!(Path::new(&live).exists());

        let freed = store.delete_specific(std::slice::from_ref(&dead), false).await.unwrap();
        assert_eq!(freed, 2000, "two dead paths of 1000 bytes each");
        assert!(store.find_by_path(&dead).await.unwrap().is_none());
        assert!(store.find_by_path(&referrer).await.unwrap().is_none());
        assert!(!Path::new(&dead).exists() && !Path::new(&referrer).exists());
        assert!(store.find_by_path(&live).await.unwrap().is_some());
    }

    // ── nar_node_from_path tests ────────────────────────────────

    #[test]
    fn nar_node_from_path_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, b"hello").unwrap();
        let node = nar_node_from_path(&file).unwrap();
        match node {
            sui_compat::nar::NarNode::Regular { executable, contents } => {
                assert!(!executable);
                assert_eq!(contents, b"hello");
            }
            _ => panic!("expected Regular"),
        }
    }

    #[test]
    fn nar_node_from_path_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"aaa").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"bbb").unwrap();
        let node = nar_node_from_path(dir.path()).unwrap();
        match node {
            sui_compat::nar::NarNode::Directory { entries } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].name, "a.txt");
                assert_eq!(entries[1].name, "b.txt");
            }
            _ => panic!("expected Directory"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn nar_node_from_path_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"data").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let node = nar_node_from_path(&link).unwrap();
        match node {
            sui_compat::nar::NarNode::Symlink { target: t } => {
                assert!(t.contains("target"));
            }
            _ => panic!("expected Symlink"),
        }
    }

    // ── dir_size tests ─────────────────────────────────────────

    #[test]
    fn dir_size_of_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("size-test.txt");
        std::fs::write(&file, b"12345").unwrap();
        let size = dir_size(&file);
        assert!(size >= 5); // At least the bytes we wrote.
    }

    #[test]
    fn dir_size_of_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"aaa").unwrap();
        std::fs::write(dir.path().join("b"), b"bbbbb").unwrap();
        let size = dir_size(dir.path());
        assert!(size >= 8); // At least 3 + 5 bytes.
    }

    #[test]
    fn dir_size_of_nonexistent_is_zero() {
        assert_eq!(dir_size(Path::new("/nonexistent/path/xyz")), 0);
    }

    // ── find_gc_roots ──────────────────────────────────────────

    #[test]
    fn find_gc_roots_with_no_dirs() {
        // Using a store dir that doesn't exist — should return empty.
        let roots = find_gc_roots("/nonexistent/store");
        assert!(roots.is_empty());
    }

    #[test]
    fn find_gc_roots_is_public() {
        // Verify the function is accessible from outside the module.
        // This is a compile-time test — if it compiles, the function is pub.
        let _roots = find_gc_roots("/nix/store");
    }

    // ── sha256_file tests ─────────────────────────────────────

    #[test]
    fn sha256_file_regular() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, b"hello world").unwrap();
        let hash = sha256_file(&file).unwrap();
        // SHA-256 of "hello world" is well known.
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn sha256_file_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("empty");
        std::fs::write(&file, b"").unwrap();
        let hash = sha256_file(&file).unwrap();
        // SHA-256 of empty string.
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_file_nonexistent_errors() {
        let result = sha256_file(Path::new("/nonexistent/file"));
        assert!(result.is_err());
    }

    // ── walk_files_recursive tests ─────────────────────────────

    #[test]
    fn walk_files_recursive_single_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, b"data").unwrap();

        let mut found = Vec::new();
        walk_files_recursive(dir.path(), &mut |p: &Path| {
            found.push(p.to_owned());
        });
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], file);
    }

    #[test]
    fn walk_files_recursive_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/c.txt"), b"deep").unwrap();
        std::fs::write(dir.path().join("top.txt"), b"top").unwrap();

        let mut found = Vec::new();
        walk_files_recursive(dir.path(), &mut |p: &Path| {
            found.push(p.to_owned());
        });
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn walk_files_recursive_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut found = Vec::new();
        walk_files_recursive(dir.path(), &mut |p: &Path| {
            found.push(p.to_owned());
        });
        assert!(found.is_empty());
    }

    #[test]
    fn walk_files_recursive_nonexistent() {
        let mut found = Vec::new();
        walk_files_recursive(Path::new("/nonexistent/dir"), &mut |p: &Path| {
            found.push(p.to_owned());
        });
        assert!(found.is_empty());
    }

    #[test]
    fn walk_files_recursive_single_file_input() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("single.txt");
        std::fs::write(&file, b"data").unwrap();

        let mut found = Vec::new();
        walk_files_recursive(&file, &mut |p: &Path| {
            found.push(p.to_owned());
        });
        assert_eq!(found.len(), 1);
    }

    // ── optimise_store tests ──────────────────────────────────

    #[tokio::test]
    async fn optimise_empty_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalStore::open_in_memory_with_dir(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = store.optimise_store(false).await.unwrap();
        assert_eq!(result.files_linked, 0);
        assert_eq!(result.bytes_saved, 0);
    }

    #[tokio::test]
    async fn optimise_dry_run_does_not_modify() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg_dir = tmp.path().join("abc-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("file1.txt"), b"duplicate content").unwrap();

        let pkg_dir2 = tmp.path().join("def-pkg");
        std::fs::create_dir_all(&pkg_dir2).unwrap();
        std::fs::write(pkg_dir2.join("file2.txt"), b"duplicate content").unwrap();

        let store = LocalStore::open_in_memory_with_dir(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = store.optimise_store(true).await.unwrap();
        // dry_run should report files that would be linked.
        assert_eq!(result.files_linked, 1);
        assert!(result.bytes_saved > 0);

        // Verify files were NOT actually hard-linked.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m1 = std::fs::metadata(pkg_dir.join("file1.txt")).unwrap();
            let m2 = std::fs::metadata(pkg_dir2.join("file2.txt")).unwrap();
            assert_eq!(m1.nlink(), 1);
            assert_eq!(m2.nlink(), 1);
        }
    }

    #[tokio::test]
    async fn optimise_links_duplicate_files() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg_dir = tmp.path().join("abc-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("file1.txt"), b"same content here").unwrap();

        let pkg_dir2 = tmp.path().join("def-pkg");
        std::fs::create_dir_all(&pkg_dir2).unwrap();
        std::fs::write(pkg_dir2.join("file2.txt"), b"same content here").unwrap();

        let store = LocalStore::open_in_memory_with_dir(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = store.optimise_store(false).await.unwrap();
        assert_eq!(result.files_linked, 1);
        assert!(result.bytes_saved > 0);

        // Verify files are now hard-linked (same inode).
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m1 = std::fs::metadata(pkg_dir.join("file1.txt")).unwrap();
            let m2 = std::fs::metadata(pkg_dir2.join("file2.txt")).unwrap();
            assert_eq!(m1.ino(), m2.ino());
            assert!(m1.nlink() > 1);
        }
    }

    #[tokio::test]
    async fn optimise_skips_unique_files() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg_dir = tmp.path().join("abc-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("file1.txt"), b"content A").unwrap();

        let pkg_dir2 = tmp.path().join("def-pkg");
        std::fs::create_dir_all(&pkg_dir2).unwrap();
        std::fs::write(pkg_dir2.join("file2.txt"), b"content B").unwrap();

        let store = LocalStore::open_in_memory_with_dir(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = store.optimise_store(false).await.unwrap();
        assert_eq!(result.files_linked, 0);
        assert_eq!(result.bytes_saved, 0);
    }

    #[tokio::test]
    async fn optimise_nonexistent_store_dir() {
        let store = LocalStore::open_in_memory_with_dir("/nonexistent/store/path")
            .await
            .unwrap();
        let result = store.optimise_store(false).await.unwrap();
        assert_eq!(result.files_linked, 0);
        assert_eq!(result.bytes_saved, 0);
    }

    #[tokio::test]
    async fn optimise_already_linked_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg_dir = tmp.path().join("abc-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let file1 = pkg_dir.join("file1.txt");
        std::fs::write(&file1, b"linked content").unwrap();

        let pkg_dir2 = tmp.path().join("def-pkg");
        std::fs::create_dir_all(&pkg_dir2).unwrap();
        let file2 = pkg_dir2.join("file2.txt");
        // Create a hard link manually.
        std::fs::hard_link(&file1, &file2).unwrap();

        let store = LocalStore::open_in_memory_with_dir(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = store.optimise_store(false).await.unwrap();
        // Should skip the already-linked files.
        assert_eq!(result.files_linked, 0);
        assert_eq!(result.bytes_saved, 0);
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;
    use crate::traits::Store;
    use sea_orm::{ConnectionTrait, TransactionTrait};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waits_out_another_writer_as_cppnix_does() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite");
        std::fs::File::create(&db).unwrap();
        let store = LocalStore::open_rw(&db).await.unwrap();
        store.create_tables().await.unwrap();
        let holder = LocalStore::open_rw(&db).await.unwrap();
        let txn = holder.db().begin().await.unwrap();
        txn.execute_unprepared("CREATE TABLE busy_hold (x INTEGER)").await.unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(7)).await;
            txn.commit().await.unwrap();
        });
        let info = crate::traits::PathInfo {
            path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-busy".to_string(),
            nar_hash: format!("sha256:{}", "0".repeat(64)),
            nar_size: 1,
            references: vec![],
            deriver: None,
            signatures: vec![],
            registration_time: 0,
            content_address: None,
        };
        let started = std::time::Instant::now();
        store.register_path(&info).await.expect("the write waits for the other writer instead of failing");
        assert!(started.elapsed() >= std::time::Duration::from_secs(6));
        release.await.unwrap();
    }
}
