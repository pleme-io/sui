//! Pure-Rust git helpers using `gix` (gitoxide).
//!
//! Replaces all `Command::new("git")` process spawning with in-process
//! library calls. Every public function in this module corresponds to a
//! git CLI operation that was previously shelled out to.

use std::path::Path;
use std::process::Command;

use sui_compat::nix_conf::AccessTokens;

pub(crate) struct HttpAuth {
    config_key: String,
    header: String,
}

impl std::fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpAuth").field("config_key", &self.config_key).finish_non_exhaustive()
    }
}

pub(crate) fn http_auth(url: &str, tokens: &AccessTokens) -> Option<HttpAuth> {
    let url = url.strip_prefix("git+").unwrap_or(url);
    let (scheme, rest) = url.split_once("://")?;
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = authority
        .strip_prefix('[')
        .and_then(|h| h.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| authority.rsplit_once(':').map_or(authority, |(h, _)| h));
    match scheme {
        "https" => {}
        "http" if matches!(host, "localhost" | "127.0.0.1" | "::1") => {}
        _ => return None,
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let token = tokens.for_url(authority, &format!("{authority}/{path}"))?;
    Some(HttpAuth {
        config_key: format!("http.{scheme}://{authority}/.extraHeader"),
        header: basic_auth_header(token),
    })
}

/// The `Authorization: Basic` header git sends for an access token, in the
/// user:password form each forge accepts for it.
pub(crate) fn basic_auth_header(token: &str) -> String {
    let user_pass = match token.split_once(':') {
        Some(("PAT" | "OAuth2", value)) => format!("oauth2:{value}"),
        _ => format!("x-access-token:{token}"),
    };
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(user_pass);
    format!("Authorization: Basic {encoded}")
}

fn add_config_env(cmd: &mut Command, key: &str, value: &str) {
    let base = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    cmd.env(format!("GIT_CONFIG_KEY_{base}"), key)
        .env(format!("GIT_CONFIG_VALUE_{base}"), value)
        .env("GIT_CONFIG_COUNT", (base + 1).to_string());
}

pub(crate) fn remote_git(url: &str, tokens: &AccessTokens) -> Command {
    let mut cmd = Command::new("git");
    if let Some(auth) = http_auth(url, tokens) {
        add_config_env(&mut cmd, &auth.config_key, &auth.header);
    }
    cmd
}

/// One way of asking GitHub for its refs over the git protocol, which no
/// REST quota meters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LsRemoteAttempt {
    pub url: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub extra_header: Option<(String, String)>,
}

/// The ref patterns `git ls-remote` is asked for, so the server sends only the
/// refs `ref_name` can resolve to. A tag's peeled line is named explicitly:
/// a pattern matches whole names, and `refs/tags/v1^{}` is not `refs/tags/v1`.
#[must_use]
pub(crate) fn ls_remote_patterns(ref_name: &str) -> Vec<String> {
    if ref_name == "HEAD" {
        return vec!["HEAD".to_string()];
    }
    if ref_name.starts_with("refs/") {
        return vec![ref_name.to_string(), format!("{ref_name}^{{}}")];
    }
    vec![
        format!("refs/heads/{ref_name}"),
        format!("refs/tags/{ref_name}"),
        format!("refs/tags/{ref_name}^{{}}"),
    ]
}

/// The attempts, in order: HTTPS with the token as an extra header (or
/// anonymous), then SSH in batch mode for a host whose credential is a key.
/// Neither may prompt: a fetcher that waits on a terminal hangs a build.
#[must_use]
pub(crate) fn github_ls_remote_attempts(
    owner: &str,
    repo: &str,
    ref_name: &str,
    token: Option<&str>,
) -> Vec<LsRemoteAttempt> {
    let patterns = ls_remote_patterns(ref_name);
    let no_prompt = ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    let https = format!("https://github.com/{owner}/{repo}.git");
    let mut https_args = vec!["-c".to_string(), "credential.helper=".to_string(), "ls-remote".to_string(), https.clone()];
    https_args.extend(patterns.iter().cloned());
    let ssh = format!("git@github.com:{owner}/{repo}.git");
    let mut ssh_args = vec!["ls-remote".to_string(), ssh.clone()];
    ssh_args.extend(patterns);
    let mut ssh_env = vec![no_prompt.clone()];
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        ssh_env.push(("GIT_SSH_COMMAND".to_string(), "ssh -o BatchMode=yes".to_string()));
    }
    vec![
        LsRemoteAttempt {
            url: https,
            args: https_args,
            env: vec![no_prompt],
            extra_header: token.map(|t| ("http.https://github.com/.extraHeader".to_string(), basic_auth_header(t))),
        },
        LsRemoteAttempt { url: ssh, args: ssh_args, env: ssh_env, extra_header: None },
    ]
}

/// The commit `ref_name` names on GitHub now, read with `git ls-remote`.
///
/// # Errors
/// Every attempt failed or no attempt listed the ref; each reason is kept.
pub(crate) fn github_ls_remote(owner: &str, repo: &str, ref_name: &str, token: Option<&str>) -> Result<String, String> {
    let mut failures = Vec::new();
    for attempt in github_ls_remote_attempts(owner, repo, ref_name, token) {
        let mut cmd = Command::new("git");
        if let Some((key, value)) = &attempt.extra_header {
            add_config_env(&mut cmd, key, value);
        }
        let output = cmd
            .args(&attempt.args)
            .envs(attempt.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .output();
        match output {
            Ok(o) if o.status.success() => {
                let listing = String::from_utf8_lossy(&o.stdout);
                match ls_remote_commit(&listing, ref_name) {
                    Some(sha) => return Ok(sha),
                    None => failures.push(format!("{}: ref {ref_name} not listed", attempt.url)),
                }
            }
            Ok(o) => failures.push(format!("{}: {}", attempt.url, String::from_utf8_lossy(&o.stderr).trim())),
            Err(e) => failures.push(format!("{}: git: {e}", attempt.url)),
        }
    }
    Err(failures.join("; "))
}

/// The commit `ref_name` names in `git ls-remote` output (`<sha>\t<ref>`
/// lines): `HEAD`, a full `refs/...` name, else a branch before a tag before
/// an exact name. An annotated tag answers its peeled `^{}` commit, never the
/// tag object.
#[must_use]
pub fn ls_remote_commit(listing: &str, ref_name: &str) -> Option<String> {
    let rows: Vec<(&str, &str)> = listing
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(sha, name)| (sha.trim(), name.trim()))
        .collect();
    let candidates = if ref_name == "HEAD" || ref_name.starts_with("refs/") {
        vec![ref_name.to_string()]
    } else {
        vec![format!("refs/heads/{ref_name}"), format!("refs/tags/{ref_name}"), ref_name.to_string()]
    };
    let lookup = |name: &str| rows.iter().find(|(_, n)| *n == name).map(|(sha, _)| (*sha).to_string());
    candidates
        .iter()
        .find_map(|c| lookup(&format!("{c}^{{}}")).or_else(|| lookup(c)))
}

fn load_tokens() -> Result<AccessTokens, String> {
    crate::fetcher::access_tokens().map_err(|e| e.to_string())
}

pub fn remote_command(url: &str) -> Result<Command, String> {
    Ok(remote_git(url, &load_tokens()?))
}

/// Clone a remote repository into `dest`.
///
/// Parameters:
/// - `url`: remote URL (HTTPS or file://)
/// - `dest`: target directory (must not exist or be empty)
/// - `branch`: optional branch/ref name to checkout after clone
/// - `shallow`: when true, fetches only the latest commit (like `--depth 1`)
/// - `submodules`: when true, recursively initializes submodules
pub fn clone(
    url: &str,
    dest: &Path,
    branch: Option<&str>,
    shallow: bool,
    submodules: bool,
) -> Result<gix::Repository, String> {
    clone_using(url, dest, branch, shallow, submodules, &load_tokens()?)
}

fn clone_using(
    url: &str,
    dest: &Path,
    branch: Option<&str>,
    shallow: bool,
    submodules: bool,
    tokens: &AccessTokens,
) -> Result<gix::Repository, String> {
    // Use git CLI for clone operations. gix's edition-2024 fork panics
    // on background threads during fetch for certain refspec patterns.
    // git CLI is reliable and clone only happens on cache miss.
    let mut args = vec!["clone".to_string()];
    if shallow {
        args.extend(["--depth".into(), "1".into()]);
    }
    if let Some(br) = branch {
        args.extend(["--branch".into(), br.to_string()]);
    }
    args.push(url.to_string());
    args.push(dest.to_string_lossy().into_owned());

    let first = remote_git(url, tokens)
        .args(&args)
        .stdout(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git clone {url}: {e}"))?;

    if !first.status.success() {
        let _ = std::fs::remove_dir_all(dest);
        if shallow {
            // Retry without shallow (some transports don't support it)
            let mut retry_args = vec!["clone".to_string()];
            if let Some(br) = branch {
                retry_args.extend(["--branch".into(), br.to_string()]);
            }
            retry_args.push(url.to_string());
            retry_args.push(dest.to_string_lossy().into_owned());
            let retry = remote_git(url, tokens)
                .args(&retry_args)
                .stdout(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("git clone retry: {e}"))?;
            if !retry.status.success() {
                return Err(format!(
                    "git clone {url} failed: {}",
                    String::from_utf8_lossy(&retry.stderr).trim()
                ));
            }
        } else {
            return Err(format!(
                "git clone {url} failed: {}",
                String::from_utf8_lossy(&first.stderr).trim()
            ));
        }
    }

    let repo = gix::open(dest)
        .map_err(|e| format!("open cloned repo: {e}"))?;

    if submodules {
        init_submodules_recursive(&repo, tokens)?;
    }

    Ok(repo)
}

/// Recursively initialize and update all submodules.
fn init_submodules_recursive(repo: &gix::Repository, tokens: &AccessTokens) -> Result<(), String> {
    let modules = match repo.submodules() {
        Ok(Some(mods)) => mods,
        Ok(None) => return Ok(()),
        Err(e) => return Err(format!("list submodules: {e}")),
    };

    let workdir = repo
        .workdir()
        .ok_or("repo has no worktree")?;

    for sub in modules {
        let name = sub.name().to_string();
        let sub_url = match sub.url() {
            Ok(url) => url.to_bstring().to_string(),
            Err(e) => return Err(format!("submodule {name} url: {e}")),
        };
        let sub_path = sub.path().map_err(|e| format!("submodule {name} path: {e}"))?;
        let dest = workdir.join(sub_path.to_string());

        if !dest.exists() {
            clone_using(&sub_url, &dest, None, false, true, tokens)
                .map_err(|e| format!("clone submodule {name}: {e}"))?;
        }
    }
    Ok(())
}

/// Checkout a specific revision (commit SHA) in an already-cloned repo.
///
/// This detaches HEAD at the given commit and resets the working tree.
fn fetch_rev(repo_path: &Path, rev: &str) -> Result<(), String> {
    let origin = gix::open(repo_path)
        .ok()
        .and_then(|r| {
            r.find_remote("origin")
                .ok()
                .and_then(|o| o.url(gix::remote::Direction::Fetch).map(|u| u.to_bstring().to_string()))
        })
        .unwrap_or_default();
    let out = remote_git(&origin, &load_tokens()?)
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--quiet", "origin", rev])
        .stdout(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git fetch origin {rev}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "rev {rev} is on no ref the clone fetched, and git fetch origin {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn checkout_rev(repo_path: &Path, rev: &str) -> Result<(), String> {
    let oid = gix::ObjectId::from_hex(rev.as_bytes())
        .map_err(|e| format!("invalid rev {rev}: {e}"))?;
    if gix::open(repo_path).map_err(|e| format!("open {}: {e}", repo_path.display()))?.find_object(oid).is_err() {
        fetch_rev(repo_path, rev)?;
    }
    let repo = gix::open(repo_path)
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;

    let commit = repo
        .find_object(oid)
        .map_err(|e| format!("rev {rev} not found: {e}"))?
        .into_commit();

    let tree = commit
        .tree()
        .map_err(|e| format!("tree for {rev}: {e}"))?;

    // Detach HEAD at the commit by writing HEAD directly
    let head_path = repo.git_dir().join("HEAD");
    std::fs::write(&head_path, format!("{oid}\n"))
        .map_err(|e| format!("write HEAD: {e}"))?;

    let workdir = repo
        .workdir()
        .ok_or("repo has no worktree")?;

    // Remove existing working tree files (except .git)
    for entry in std::fs::read_dir(workdir).map_err(|e| format!("read workdir: {e}"))? {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }

    // Write tree contents to the working directory
    write_tree_to_workdir(&repo, &tree, workdir)?;

    Ok(())
}

/// Recursively write a tree's contents to a directory.
fn write_tree_to_workdir(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    dest: &Path,
) -> Result<(), String> {
    for entry in tree.iter() {
        let entry = entry.map_err(|e| format!("tree entry: {e}"))?;
        let name = entry.filename().to_string();
        let path = dest.join(&name);

        match entry.mode().kind() {
            gix::objs::tree::EntryKind::Blob | gix::objs::tree::EntryKind::BlobExecutable => {
                let obj = repo
                    .find_object(entry.oid())
                    .map_err(|e| format!("find blob {}: {e}", entry.oid()))?;
                std::fs::write(&path, &obj.data)
                    .map_err(|e| format!("write {}: {e}", path.display()))?;

                #[cfg(unix)]
                if entry.mode().kind() == gix::objs::tree::EntryKind::BlobExecutable {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                }
            }
            gix::objs::tree::EntryKind::Tree => {
                std::fs::create_dir_all(&path)
                    .map_err(|e| format!("mkdir {}: {e}", path.display()))?;
                let subtree = repo
                    .find_object(entry.oid())
                    .map_err(|e| format!("find tree {}: {e}", entry.oid()))?
                    .into_tree();
                write_tree_to_workdir(repo, &subtree, &path)?;
            }
            gix::objs::tree::EntryKind::Link => {
                // Symlink (git mode 120000): the blob's bytes ARE the link
                // target. CppNix's fetchGit materialises these as real
                // symlinks and NARs them as `type=symlink` nodes; skipping
                // them (the prior behaviour) dropped every symlinked file
                // from the tree, so the copy-to-store NAR — and every
                // dependent output path — diverged from nix.
                let obj = repo
                    .find_object(entry.oid())
                    .map_err(|e| format!("find symlink blob {}: {e}", entry.oid()))?;
                let target = std::path::PathBuf::from(
                    std::str::from_utf8(&obj.data)
                        .map_err(|e| format!("symlink target not utf-8 for {}: {e}", path.display()))?,
                );
                #[cfg(unix)]
                {
                    let _ = std::fs::remove_file(&path);
                    std::os::unix::fs::symlink(&target, &path)
                        .map_err(|e| format!("symlink {} -> {}: {e}", path.display(), target.display()))?;
                }
                #[cfg(not(unix))]
                {
                    // Non-unix: fall back to writing the target text (best
                    // effort; the fleet's fetch parity target is unix).
                    std::fs::write(&path, &obj.data)
                        .map_err(|e| format!("write symlink-as-file {}: {e}", path.display()))?;
                }
            }
            _ => {
                // Skip gitlinks (submodule commits); submodule content is
                // materialised separately via init_submodules_recursive.
            }
        }
    }
    Ok(())
}

/// Get the full commit hash of HEAD (equivalent to `git rev-parse HEAD`).
pub fn head_rev(repo_path: &Path) -> Result<String, String> {
    let repo = gix::open(repo_path)
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;
    let head = repo
        .head_commit()
        .map_err(|e| format!("head commit: {e}"))?;
    Ok(head.id.to_string())
}

/// Fingerprint a local flake directory's git state for eval-cache keying.
///
/// Returns `Some(head_rev)` iff `dir` is a git worktree with NO uncommitted
/// changes to TRACKED files (clean) — the committed rev then fully identifies
/// everything a git flake's `self.rev`/`self.lastModified` exposes AND the
/// tree's tracked content (a git flake's source excludes untracked files, so
/// they are correctly ignored here, matching nix's flake-source semantics).
///
/// Returns `None` when the tree is DIRTY (its `self.dirtyShortRev` hashes the
/// whole working tree — content the eval-cache key cannot cheaply capture) or
/// is not a git repo. The caller treats `None` as "do not cache", so a stale
/// self-derived byte (e.g. `darwin-system-…dirty` served after a commit) can
/// never be returned from the cache across a git-state change.
///
/// Uses `git diff --quiet HEAD` (exit 0 = clean, 1 = dirty, other = not-a-repo
/// / no-HEAD) — the cheapest reliable tracked-changes check.
#[must_use]
pub fn clean_worktree_rev(dir: &Path) -> Option<String> {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["diff", "--quiet", "HEAD"])
        .status()
        .ok()?;
    if !status.success() {
        return None; // dirty tracked changes, not a repo, or no HEAD → don't cache
    }
    head_rev(dir).ok()
}

/// Count the number of commits reachable from HEAD
/// (equivalent to `git rev-list --count HEAD`).
pub fn rev_count(repo_path: &Path) -> Result<i64, String> {
    let repo = gix::open(repo_path)
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;
    let head = repo
        .head_commit()
        .map_err(|e| format!("head commit: {e}"))?;

    let mut count: i64 = 0;
    let walk = repo
        .rev_walk([head.id])
        .all()
        .map_err(|e| format!("rev walk: {e}"))?;

    for info in walk {
        let _info = info.map_err(|e| format!("rev walk step: {e}"))?;
        count += 1;
    }

    Ok(count)
}

/// Get the committer timestamp of HEAD in seconds since epoch
/// (equivalent to `git log -1 --format=%ct`).
pub fn head_timestamp(repo_path: &Path) -> Result<i64, String> {
    let repo = gix::open(repo_path)
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;
    let head = repo
        .head_commit()
        .map_err(|e| format!("head commit: {e}"))?;
    let commit = head
        .decode()
        .map_err(|e| format!("decode commit: {e}"))?;
    let committer = commit
        .committer()
        .map_err(|e| format!("parse committer: {e}"))?;
    Ok(committer.seconds())
}

/// List remote refs and find the commit SHA for a given ref name
/// (equivalent to `git ls-remote <url> <ref>`).
///
/// Searches for the ref in `refs/heads/<ref_name>`, `refs/tags/<ref_name>`,
/// and as a direct match.
pub fn ls_remote(url: &str, ref_name: &str) -> Result<String, String> {
    // For file:// URLs, open the repo directly and read refs.
    // This avoids the transport layer complexity.
    if let Some(path) = url.strip_prefix("file://") {
        return ls_remote_local(Path::new(path), ref_name);
    }

    // For network URLs, use git CLI (gix's remote connect panics on
    // background threads in our edition-2024 fork).
    let output = remote_command(url)?
        .args(["ls-remote", url])
        .output()
        .map_err(|e| format!("git ls-remote {url}: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "git ls-remote failed for {url}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    ls_remote_commit(&String::from_utf8_lossy(&output.stdout), ref_name)
        .ok_or_else(|| format!("ref {ref_name} not found in remote {url}"))
}

/// Extract name and oid from a handshake Ref.
fn ref_to_name_oid(r: &gix::protocol::handshake::Ref) -> (String, Option<String>) {
    match r {
        gix::protocol::handshake::Ref::Direct { full_ref_name, object } => {
            (full_ref_name.to_string(), Some(object.to_string()))
        }
        gix::protocol::handshake::Ref::Symbolic { full_ref_name, object, .. } => {
            (full_ref_name.to_string(), Some(object.to_string()))
        }
        gix::protocol::handshake::Ref::Peeled { full_ref_name, object, .. } => {
            (full_ref_name.to_string(), Some(object.to_string()))
        }
        gix::protocol::handshake::Ref::Unborn { .. } => (String::new(), None),
    }
}

/// List refs from a local repository by opening it directly.
fn ls_remote_local(repo_path: &Path, ref_name: &str) -> Result<String, String> {
    let repo = gix::open(repo_path)
        .map_err(|e| format!("open {}: {e}", repo_path.display()))?;

    // Search patterns in priority order
    let candidates = [
        format!("refs/heads/{ref_name}"),
        format!("refs/tags/{ref_name}"),
        ref_name.to_string(),
    ];

    for pattern in &candidates {
        if let Ok(reference) = repo.find_reference(pattern.as_str()) {
            let id = reference
                .into_fully_peeled_id()
                .map_err(|e| format!("peel ref {pattern}: {e}"))?;
            return Ok(id.to_string());
        }
    }

    // Also check HEAD
    if ref_name == "HEAD" {
        let head = repo
            .head_id()
            .map_err(|e| format!("head id: {e}"))?;
        return Ok(head.to_string());
    }

    Err(format!("ref {ref_name} not found in remote file://{}", repo_path.display()))
}

/// Initialize a new bare/non-bare git repository (for test helpers).
/// Equivalent to `git init -b <branch>`.
pub fn init_repo(path: &Path, initial_branch: &str) -> Result<gix::Repository, String> {
    let repo = gix::init(path)
        .map_err(|e| format!("init {}: {e}", path.display()))?;

    // gix::init creates HEAD -> refs/heads/main by default.
    // If a different branch is requested, update HEAD.
    if initial_branch != "main" {
        let head_path = repo.git_dir().join("HEAD");
        std::fs::write(
            &head_path,
            format!("ref: refs/heads/{initial_branch}\n"),
        )
        .map_err(|e| format!("set HEAD to {initial_branch}: {e}"))?;
    }

    Ok(repo)
}

/// Create an initial commit in the given repo.
/// Adds all files in the working directory and commits them.
pub fn commit_all(
    repo: &gix::Repository,
    message: &str,
    name: &str,
    email: &str,
) -> Result<gix::ObjectId, String> {
    let workdir = repo
        .workdir()
        .ok_or("repo has no worktree")?;

    // Build a tree from the working directory files
    let tree_id = build_tree_from_workdir(repo, workdir)?;

    let time = gix::date::Time::now_local_or_utc();
    let mut time_buf = gix::date::parse::TimeBuf::default();
    let sig = gix::actor::Signature {
        name: name.into(),
        email: email.into(),
        time,
    };
    let sig_ref = sig.to_ref(&mut time_buf);

    // Check if there is a parent commit
    let parent_ids: Vec<gix::ObjectId> = match repo.head_commit() {
        Ok(c) => vec![c.id],
        Err(_) => vec![],
    };

    let commit_id = repo
        .commit_as(
            sig_ref,
            sig_ref,
            "HEAD",
            message,
            tree_id,
            parent_ids.iter().copied(),
        )
        .map_err(|e| format!("commit: {e}"))?;

    Ok(commit_id.detach())
}

/// Build a tree object from all files in the working directory.
fn build_tree_from_workdir(
    repo: &gix::Repository,
    workdir: &Path,
) -> Result<gix::ObjectId, String> {
    let empty_tree = repo.empty_tree();
    let mut editor = repo
        .edit_tree(empty_tree.id)
        .map_err(|e| format!("create tree editor: {e}"))?;

    add_files_to_tree(&mut editor, repo, workdir, workdir)?;

    let tree_id = editor
        .write()
        .map_err(|e| format!("write tree: {e}"))?;

    Ok(tree_id.detach())
}

/// Recursively add files from a directory to a tree editor.
fn add_files_to_tree(
    editor: &mut gix::object::tree::Editor<'_>,
    repo: &gix::Repository,
    base: &Path,
    dir: &Path,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("read dir {}: {e}", dir.display()))?;

    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let relative = path
            .strip_prefix(base)
            .map_err(|e| format!("strip prefix: {e}"))?;

        // Skip .git directory
        if file_name == ".git" {
            continue;
        }

        let metadata = entry
            .metadata()
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;

        if metadata.is_file() {
            let data = std::fs::read(&path)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            let blob_id = repo
                .write_blob(&data)
                .map_err(|e| format!("write blob {}: {e}", path.display()))?;

            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 != 0 {
                    gix::objs::tree::EntryKind::BlobExecutable
                } else {
                    gix::objs::tree::EntryKind::Blob
                }
            };
            #[cfg(not(unix))]
            let mode = gix::objs::tree::EntryKind::Blob;

            // Convert path to forward-slash string for gix's ToComponents
            let relative_str = relative.to_string_lossy().replace('\\', "/");
            editor
                .upsert(relative_str.as_str(), mode, blob_id.detach())
                .map_err(|e| format!("upsert {}: {e}", relative.display()))?;
        } else if metadata.is_dir() {
            add_files_to_tree(editor, repo, base, &path)?;
        }
    }

    Ok(())
}

/// Set a config key in the repo's local config.
///
/// Appends to the git config file directly. This is a simple append-based
/// writer that works correctly because git reads the last value for duplicate keys.
pub fn set_config(repo: &gix::Repository, key: &str, value: &str) -> Result<(), String> {
    let config_path = repo.git_dir().join("config");

    // Parse key as section.name or section.subsection.name
    let parts: Vec<&str> = key.splitn(2, '.').collect();
    if parts.len() != 2 {
        return Err(format!("invalid config key: {key}"));
    }

    let section_name = parts[0];
    let remaining = parts[1];
    let (subsection, key_name) = if let Some(dot_pos) = remaining.rfind('.') {
        (Some(&remaining[..dot_pos]), &remaining[dot_pos + 1..])
    } else {
        (None, remaining)
    };

    // Build the INI section header
    let header = if let Some(sub) = subsection {
        format!("[{section_name} \"{sub}\"]")
    } else {
        format!("[{section_name}]")
    };

    // Read existing config or start fresh
    let mut content = std::fs::read_to_string(&config_path).unwrap_or_default();

    // Append section and key
    if !content.ends_with('\n') && !content.is_empty() {
        content.push('\n');
    }
    content.push_str(&format!("{header}\n\t{key_name} = {value}\n"));

    std::fs::write(&config_path, content)
        .map_err(|e| format!("write config: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(suffix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "sui_git_test_{suffix}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn init_and_commit() {
        let dir = temp_dir("init_commit");
        fs::create_dir_all(&dir).unwrap();

        let repo = init_repo(&dir, "main").unwrap();
        set_config(&repo, "user.email", "test@sui.local").unwrap();
        set_config(&repo, "user.name", "sui-test").unwrap();

        fs::write(dir.join("README"), "hello").unwrap();
        let oid = commit_all(&repo, "initial", "sui-test", "test@sui.local").unwrap();

        assert!(!oid.is_null());
        assert_eq!(head_rev(&dir).unwrap().len(), 40);
        assert_eq!(rev_count(&dir).unwrap(), 1);
        assert!(head_timestamp(&dir).unwrap() > 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_worktree_rev_clean_vs_dirty() {
        // Build the repo with the `git` CLI — the faithful real-world scenario
        // (operator flake dirs are git-CLI-managed with a consistent index).
        // `clean_worktree_rev` uses `git diff --quiet HEAD`, which reads that
        // index; a gix-created repo can leave a stale index the CLI reads as
        // dirty (harmless — it would just return None / not-cache — but not the
        // case under test here).
        let dir = temp_dir("clean_rev");
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C").arg(&dir).args(args)
                .output().unwrap()
        };
        // A CI/sandbox may have no `git` on PATH — skip rather than false-fail.
        if git(&["init", "-q"]).status.success() == false {
            eprintln!("skip clean_worktree_rev test: git init unavailable");
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        git(&["config", "user.email", "test@sui.local"]);
        git(&["config", "user.name", "sui-test"]);
        fs::write(dir.join("flake.nix"), "{ outputs = _: {}; }").unwrap();
        git(&["add", "-A"]);
        // `--no-verify`: the pleme-io fleet installs a GLOBAL commit-msg hook
        // (core.hooksPath) that refuses ~75 placeholder subjects, "initial"
        // among them. Without this the fixture commit never lands, HEAD has no
        // commits, and the test dies as `Branch 'refs/heads/main' does not have
        // any commits` — a failure with nothing to do with the code under test,
        // reproducible only on a machine carrying the fleet's git config. This
        // is the escape git provides for exactly this case, and the fleet's own
        // docs prescribe it for throwaway fixture repos.
        git(&["commit", "-q", "--no-verify", "-m", "initial"]);

        // Clean worktree → Some(head_rev).
        let rev = clean_worktree_rev(&dir);
        assert_eq!(rev.as_deref(), Some(head_rev(&dir).unwrap().as_str()),
            "a clean git worktree must fingerprint to its HEAD rev");

        // Untracked file → still clean (a git flake's source excludes untracked
        // files, so they do not change self.rev / drvPaths — matching nix).
        fs::write(dir.join("result"), "untracked-artifact").unwrap();
        assert!(clean_worktree_rev(&dir).is_some(),
            "untracked files must NOT mark the tree dirty (nix excludes them)");

        // Modify a TRACKED file → dirty → None (do not cache).
        fs::write(dir.join("flake.nix"), "{ outputs = _: { x = 1; }; }").unwrap();
        assert!(clean_worktree_rev(&dir).is_none(),
            "an uncommitted change to a tracked file must return None (dirty → don't cache)");

        // A non-git directory → None (do not cache).
        let plain = temp_dir("clean_rev_plain");
        fs::create_dir_all(&plain).unwrap();
        assert!(clean_worktree_rev(&plain).is_none(),
            "a non-git directory must return None");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&plain);
    }

    fn tokens(value: &str) -> AccessTokens {
        sui_compat::nix_conf::NixConfig::load_from(&sui_compat::nix_conf::ConfigSources {
            system: std::path::PathBuf::from("/nonexistent/sui-test/nix.conf"),
            user: vec![],
            nix_config: Some(format!("access-tokens = {value}")),
        })
        .unwrap()
        .access_tokens()
    }

    fn decoded(auth: &HttpAuth) -> String {
        use base64::Engine;
        let b64 = auth.header.strip_prefix("Authorization: Basic ").unwrap();
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b64).unwrap()).unwrap()
    }

    #[test]
    fn http_auth_is_scoped_to_hosts_with_a_token() {
        let t = tokens("github.com=GHTOKEN gitlab.example.com=PAT:GLTOKEN");
        let gh = http_auth("https://github.com/pleme-io/convergence-trait.git", &t).unwrap();
        assert_eq!(gh.config_key, "http.https://github.com/.extraHeader");
        assert_eq!(decoded(&gh), "x-access-token:GHTOKEN");
        assert!(!format!("{gh:?}").contains("GHTOKEN"));
        let gh = http_auth("git+https://github.com/pleme-io/x?ref=main", &t).unwrap();
        assert_eq!(decoded(&gh), "x-access-token:GHTOKEN");
        let gl = http_auth("https://gitlab.example.com/g/r.git", &t).unwrap();
        assert_eq!(decoded(&gl), "oauth2:GLTOKEN");
        assert!(http_auth("https://codeberg.org/a/b.git", &t).is_none());
        assert!(http_auth("http://github.com/a/b.git", &t).is_none());
        assert!(http_auth("https://me:pw@github.com/a/b.git", &t).is_none());
        assert!(http_auth("ssh://git@github.com/a/b.git", &t).is_none());
        assert!(http_auth("git@github.com:a/b.git", &t).is_none());
        assert!(http_auth("file:///tmp/github.com/x", &t).is_none());
    }

    #[test]
    fn http_auth_prefers_the_longest_path_key() {
        let t = tokens("github.com=HOST github.com/pleme-io=ORG");
        assert_eq!(decoded(&http_auth("https://github.com/pleme-io/sui", &t).unwrap()), "x-access-token:ORG");
        assert_eq!(decoded(&http_auth("https://github.com/NixOS/nix", &t).unwrap()), "x-access-token:HOST");
    }

    #[test]
    fn remote_git_keeps_the_token_off_argv() {
        let t = tokens("github.com=GHTOKEN");
        let url = "https://github.com/pleme-io/convergence-trait.git";
        let mut cmd = remote_git(url, &t);
        cmd.args(["ls-remote", url]);
        assert!(cmd.get_args().all(|a| !a.to_string_lossy().contains("GHTOKEN")));
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert!(envs.iter().any(|(k, v)| k.starts_with("GIT_CONFIG_KEY_") && v == "http.https://github.com/.extraHeader"));
        assert!(envs.iter().any(|(k, _)| k == "GIT_CONFIG_COUNT"));
        assert!(remote_git("https://codeberg.org/a/b.git", &t).get_envs().next().is_none());
    }

    fn capture_http() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                sink.lock().unwrap().push(String::from_utf8_lossy(&buf).into_owned());
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        (format!("http://127.0.0.1:{port}/pleme-io/private.git"), seen)
    }

    #[test]
    fn clone_presents_the_configured_token_and_never_reports_it() {
        let (url, seen) = capture_http();
        let dest = temp_dir("auth_clone");
        let err = clone_using(&url, &dest, None, false, false, &tokens("127.0.0.1=SECRETTOKEN")).unwrap_err();
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode("x-access-token:SECRETTOKEN");
        let requests = seen.lock().unwrap().clone();
        assert!(!requests.is_empty(), "git never reached the test server: {err}");
        assert!(
            requests.iter().all(|r| r.lines().any(|l| l.eq_ignore_ascii_case(&format!("authorization: Basic {encoded}")))),
            "a request went out without the credential: {requests:?}"
        );
        assert!(!err.contains("SECRETTOKEN") && !err.contains(&encoded), "{err}");
    }

    #[test]
    fn clone_sends_no_credential_to_a_host_without_a_token() {
        let (url, seen) = capture_http();
        let dest = temp_dir("noauth_clone");
        clone_using(&url, &dest, None, false, false, &tokens("github.com=SECRETTOKEN")).unwrap_err();
        let requests = seen.lock().unwrap().clone();
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|r| !r.to_ascii_lowercase().contains("authorization:")), "{requests:?}");
    }

    #[test]
    fn clone_local_repo() {
        let src = temp_dir("clone_src");
        fs::create_dir_all(&src).unwrap();

        let repo = init_repo(&src, "main").unwrap();
        set_config(&repo, "user.email", "test@sui.local").unwrap();
        set_config(&repo, "user.name", "sui-test").unwrap();
        fs::write(src.join("file.txt"), "content").unwrap();
        commit_all(&repo, "first", "sui-test", "test@sui.local").unwrap();

        let dest = temp_dir("clone_dest");
        let cloned = clone(
            &format!("file://{}", src.display()),
            &dest,
            None,
            false,
            false,
        )
        .unwrap();

        assert!(dest.join("file.txt").exists());
        assert_eq!(
            head_rev(&dest).unwrap(),
            head_rev(&src).unwrap()
        );

        drop(cloned);
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn checkout_rev_fetches_a_commit_no_cloned_ref_reaches() {
        let src = temp_dir("orphan_src");
        fs::create_dir_all(&src).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&src, &["init", "-q", "-b", "main"]);
        git(&src, &["config", "user.email", "test@sui.local"]);
        git(&src, &["config", "user.name", "sui-test"]);
        fs::write(src.join("a.txt"), "main").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "--no-verify", "-m", "main"]);
        git(&src, &["checkout", "-q", "-b", "side"]);
        fs::write(src.join("side.txt"), "side").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "--no-verify", "-m", "side"]);
        let side = git(&src, &["rev-parse", "HEAD"]);
        git(&src, &["update-ref", "refs/custom/side", &side]);
        git(&src, &["checkout", "-q", "main"]);
        git(&src, &["branch", "-q", "-D", "side"]);

        let dest = temp_dir("orphan_dest");
        drop(clone(&format!("file://{}", src.display()), &dest, None, false, false).unwrap());
        assert!(!dest.join("side.txt").exists());

        checkout_rev(&dest, &side).unwrap();
        assert_eq!(fs::read_to_string(dest.join("side.txt")).unwrap(), "side");

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn checkout_rev_works() {
        let dir = temp_dir("checkout");
        fs::create_dir_all(&dir).unwrap();

        let repo = init_repo(&dir, "main").unwrap();
        set_config(&repo, "user.email", "test@sui.local").unwrap();
        set_config(&repo, "user.name", "sui-test").unwrap();
        fs::write(dir.join("a.txt"), "first").unwrap();
        let first_oid = commit_all(&repo, "first", "sui-test", "test@sui.local").unwrap();
        fs::write(dir.join("b.txt"), "second").unwrap();
        commit_all(&repo, "second", "sui-test", "test@sui.local").unwrap();

        // Checkout first commit
        checkout_rev(&dir, &first_oid.to_string()).unwrap();
        assert!(!dir.join("b.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rev_count_multiple_commits() {
        let dir = temp_dir("revcount");
        fs::create_dir_all(&dir).unwrap();

        let repo = init_repo(&dir, "main").unwrap();
        set_config(&repo, "user.email", "test@sui.local").unwrap();
        set_config(&repo, "user.name", "sui-test").unwrap();

        fs::write(dir.join("a"), "1").unwrap();
        commit_all(&repo, "one", "sui-test", "test@sui.local").unwrap();
        fs::write(dir.join("b"), "2").unwrap();
        commit_all(&repo, "two", "sui-test", "test@sui.local").unwrap();
        fs::write(dir.join("c"), "3").unwrap();
        commit_all(&repo, "three", "sui-test", "test@sui.local").unwrap();

        assert_eq!(rev_count(&dir).unwrap(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    const LISTING: &str = "24e2b64fe683b5e8fb71b67b8271273a1bb6f36f\tHEAD\n\
1111111111111111111111111111111111111111\trefs/heads/main\n\
872367b841c9790fdf8726ae8fccde32fc161592\trefs/tags/2.18.0\n\
44fb1192185cdd03343da7faa08a1c605f773419\trefs/tags/2.18.0^{}\n\
3333333333333333333333333333333333333333\trefs/tags/light\n\
4444444444444444444444444444444444444444\trefs/heads/both\n\
5555555555555555555555555555555555555555\trefs/tags/both\n";

    #[test]
    fn ls_remote_reads_head_and_a_branch() {
        assert_eq!(ls_remote_commit(LISTING, "HEAD").as_deref(), Some("24e2b64fe683b5e8fb71b67b8271273a1bb6f36f"));
        assert_eq!(ls_remote_commit(LISTING, "main").as_deref(), Some("1111111111111111111111111111111111111111"));
        assert_eq!(ls_remote_commit(LISTING, "refs/heads/main").as_deref(), Some("1111111111111111111111111111111111111111"));
    }

    #[test]
    fn an_annotated_tag_resolves_to_its_peeled_commit_not_the_tag_object() {
        assert_eq!(ls_remote_commit(LISTING, "2.18.0").as_deref(), Some("44fb1192185cdd03343da7faa08a1c605f773419"));
        assert_eq!(ls_remote_commit(LISTING, "refs/tags/2.18.0").as_deref(), Some("44fb1192185cdd03343da7faa08a1c605f773419"));
        assert_eq!(ls_remote_commit(LISTING, "light").as_deref(), Some("3333333333333333333333333333333333333333"));
    }

    #[test]
    fn a_branch_wins_over_a_tag_of_the_same_name_and_an_absent_ref_is_none() {
        assert_eq!(ls_remote_commit(LISTING, "both").as_deref(), Some("4444444444444444444444444444444444444444"));
        assert_eq!(ls_remote_commit(LISTING, "absent"), None);
        assert_eq!(ls_remote_commit("", "HEAD"), None);
    }

    #[test]
    fn the_patterns_name_a_tags_peeled_line() {
        assert_eq!(ls_remote_patterns("HEAD"), vec!["HEAD"]);
        assert_eq!(ls_remote_patterns("v1"), vec!["refs/heads/v1", "refs/tags/v1", "refs/tags/v1^{}"]);
        assert_eq!(ls_remote_patterns("refs/tags/v1"), vec!["refs/tags/v1", "refs/tags/v1^{}"]);
    }

    #[test]
    fn github_ls_remote_never_prompts_and_carries_the_token_out_of_argv() {
        let attempts = github_ls_remote_attempts("pleme-io", "nix", "main", Some("fixture-token"));
        assert_eq!(attempts.len(), 2);
        let https = &attempts[0];
        assert_eq!(https.url, "https://github.com/pleme-io/nix.git");
        assert_eq!(&https.args[..4], ["-c", "credential.helper=", "ls-remote", "https://github.com/pleme-io/nix.git"]);
        assert!(https.env.contains(&("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())));
        assert!(!https.args.iter().any(|a| a.contains("fixture-token") || a.contains("Authorization")));
        let (key, header) = https.extra_header.clone().unwrap();
        assert_eq!(key, "http.https://github.com/.extraHeader");
        assert_eq!(header, basic_auth_header("fixture-token"));
        let ssh = &attempts[1];
        assert_eq!(ssh.url, "git@github.com:pleme-io/nix.git");
        assert!(ssh.env.contains(&("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())));
        assert_eq!(ssh.extra_header, None);
        assert_eq!(github_ls_remote_attempts("o", "r", "HEAD", None)[0].extra_header, None);
    }

    #[test]
    fn ls_remote_local() {
        let src = temp_dir("lsremote");
        fs::create_dir_all(&src).unwrap();

        let repo = init_repo(&src, "main").unwrap();
        set_config(&repo, "user.email", "test@sui.local").unwrap();
        set_config(&repo, "user.name", "sui-test").unwrap();
        fs::write(src.join("f"), "data").unwrap();
        commit_all(&repo, "init", "sui-test", "test@sui.local").unwrap();

        let sha = ls_remote(&format!("file://{}", src.display()), "main").unwrap();
        assert_eq!(sha.len(), 40);
        assert_eq!(sha, head_rev(&src).unwrap());

        let _ = fs::remove_dir_all(&src);
    }
}
