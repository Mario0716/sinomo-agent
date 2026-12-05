//! Pinned, fast-forward-only source updates for repository-aware rollout.
use super::*;
use std::process::Command;

pub fn rollout_repository_root(path: &Path) -> Result<PathBuf> {
    let path = fs::canonicalize(path).map_err(|source| BuildError::Io {
        path: path.display().to_string(),
        detail: source.to_string(),
    })?;
    let root = git_one_line(
        &sinomo_core::local::command_path(&path),
        &["rev-parse", "--show-toplevel"],
    )?;
    fs::canonicalize(&root).map_err(|source| BuildError::Io {
        path: root,
        detail: source.to_string(),
    })
}

fn predicate(repo: &Path, args: &[&str]) -> Result<bool> {
    let output = crate::process::noninteractive_command("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|source| BuildError::Io {
            path: "git".into(),
            detail: source.to_string(),
        })?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(BuildError::Process {
            command: format!("git {}", args.join(" ")),
            status: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
    }
}

pub fn contains_source_revision(repo: &Path, ancestor: &str, revision: &str) -> Result<bool> {
    if !matches!(ancestor.len(), 40 | 64) || !ancestor.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Ok(false);
    }
    if !predicate(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{ancestor}^{{commit}}"),
        ],
    )? {
        return Ok(false);
    }
    predicate(repo, &["merge-base", "--is-ancestor", ancestor, revision])
}

/// A prepared commit is an exception only if it is a single generated child
/// of the declared input and replaying preparation reproduces its entire tree.
fn prepared_parent(repo: &Path, head: &str) -> Result<Option<String>> {
    let parents = git_one_line(repo, &["show", "-s", "--format=%P", head])?;
    if parents.split_whitespace().count() != 1
        || git_one_line(repo, &["show", "-s", "--format=%s", head])?
            != format!("Prepare deployment of {parents}")
    {
        return Ok(None);
    }
    let file = run_git(repo, &["show", &format!("{head}:deployment-source.json")])?;
    let provenance: serde_json::Value =
        serde_json::from_str(&file).map_err(|_| BuildError::InvalidValue {
            detail: "invalid managed deployment provenance".into(),
        })?;
    if provenance["source_revision"].as_str() != Some(parents.as_str()) {
        return Err(BuildError::InvalidValue {
            detail: "deployment provenance does not match its Git parent".into(),
        });
    }
    Ok(Some(parents))
}

fn verify_generated(
    repo: &Path,
    head: &str,
    source: &Path,
    parent: &str,
    scratch: &Path,
) -> Result<()> {
    let replay = scratch.join(format!("verify-{head}"));
    let reproduced = crate::deployment_source::reproduce_source_tree(source, parent, &replay)?;
    let expected = git_one_line(repo, &["rev-parse", &format!("{head}^{{tree}}")])?;
    if git_one_line(&replay, &["rev-parse", &format!("{reproduced}^{{tree}}")])? != expected {
        return Err(BuildError::InvalidValue {
            detail: format!(
                "deployment snapshot {head} differs from the reconstruction of {parent}; refusing to replace managed work"
            ),
        });
    }
    Ok(())
}

#[derive(Debug)]
pub struct ManagedFastForward {
    managed: PathBuf,
    previous: String,
    original: String,
    revision: String,
}
impl ManagedFastForward {
    /// None means the input does not belong to this managed history. A related
    /// checkout that is behind or divergent must block the whole operation.
    pub fn plan(
        managed: &Path,
        source: &Path,
        revision: &str,
        scratch: &Path,
    ) -> Result<Option<Self>> {
        if !managed.join(".git").exists() {
            return Ok(None);
        }
        let revision = resolve_build_source_commit(source, revision)?;
        let previous = build_source_head(managed)?;
        let refuse_related = || -> Result<Option<Self>> {
            let roots = git_lines(managed, &["rev-list", "--max-parents=0", &previous])?;
            for root in roots {
                if contains_source_revision(source, &root, &revision)? {
                    return Err(BuildError::InvalidValue {
                        detail: format!(
                            "managed checkout {} at {previous} cannot fast-forward to {revision}",
                            managed.display()
                        ),
                    });
                }
            }
            Ok(None)
        };
        let original = if let Some(parent) = prepared_parent(managed, &previous)? {
            if !contains_source_revision(source, &parent, &revision)? {
                return refuse_related();
            }
            verify_generated(managed, &previous, source, &parent, scratch)?;
            parent
        } else if contains_source_revision(source, &previous, &revision)? {
            previous.clone()
        } else {
            return refuse_related();
        };
        ensure_clean_git_worktree(managed)?;
        Ok(Some(Self {
            managed: managed.to_owned(),
            previous,
            original,
            revision,
        }))
    }
    pub fn managed(&self) -> &Path {
        &self.managed
    }
    pub fn apply(&self, source: &Path) -> Result<()> {
        let _lock = lock_managed_checkout(&self.managed)?;
        self.apply_locked(source)
    }

    fn apply_locked(&self, source: &Path) -> Result<()> {
        ensure_clean_git_worktree(&self.managed)?;
        if build_source_head(&self.managed)? != self.previous {
            return Err(BuildError::InvalidValue {
                detail: "managed source changed during preparation; retry rollout".into(),
            });
        }
        if self.previous == self.revision {
            return Ok(());
        }
        let mut fetch = crate::process::noninteractive_command("git");
        fetch
            .arg("-C")
            .arg(&self.managed)
            .args(["fetch", "--no-tags", "--no-write-fetch-head", "--"])
            .arg(sinomo_core::local::command_path(source))
            .arg(&self.revision);
        checked(fetch)?;
        if !contains_source_revision(&self.managed, &self.original, &self.revision)? {
            return Err(BuildError::InvalidValue {
                detail: "managed source cannot fast-forward".into(),
            });
        }
        if self.original == self.previous {
            run_git(&self.managed, &["merge", "--ff-only", &self.revision])?;
        } else {
            // Preserve the derived artifact and leave managed source tracking the
            // reviewed upstream history for subsequent ordinary fast-forwards.
            run_git(
                &self.managed,
                &[
                    "update-ref",
                    &format!("refs/sinomo/prepared/{}", self.previous),
                    &self.previous,
                ],
            )?;
            run_git(&self.managed, &["checkout", "--detach", &self.revision])?;
        }
        if build_source_head(&self.managed)? != self.revision {
            return Err(BuildError::InvalidValue {
                detail: "managed source did not reach the selected revision".into(),
            });
        }
        Ok(())
    }
}

/// Identify installed native artifacts built before managed module checkouts were
/// recorded. Only validated build receipts whose output is installed qualify.
pub fn installed_native_build_sources(
    paths: &BuildPaths,
    installed: &std::collections::BTreeSet<(sinomo_module::ModuleId, String)>,
    repo: &Path,
    revision: &str,
    scratch: &Path,
) -> Result<std::collections::BTreeMap<sinomo_module::ModuleId, String>> {
    let mut sources = std::collections::BTreeMap::new();
    if installed.is_empty() || !paths.cache.is_dir() {
        return Ok(sources);
    }
    for entry in fs::read_dir(&paths.cache).map_err(|e| BuildError::Io {
        path: paths.cache.display().to_string(),
        detail: e.to_string(),
    })? {
        let entry = entry
            .map_err(|e| BuildError::Io {
                path: paths.cache.display().to_string(),
                detail: e.to_string(),
            })?
            .path();
        let Ok(set) = sinomo_core::network::read_object_file::<crate::BuildArtifactSetManifest>(
            &entry.join("manifest.sobj"),
        ) else {
            continue;
        };
        if set.validate().is_err() || entry != paths.cache_entry_dir(&set.provenance.build_key) {
            continue;
        }
        let matched: Vec<_> = set
            .artifacts
            .iter()
            .filter_map(|a| {
                let id = &a.native_dylib.as_ref()?.module_id;
                installed
                    .contains(&(id.clone(), a.content_hash.clone()))
                    .then_some(id)
            })
            .collect();
        let Some(built) = set
            .provenance
            .source
            .revision
            .as_deref()
            .filter(|_| !matched.is_empty())
        else {
            continue;
        };
        let original = if contains_source_revision(repo, built, revision)? {
            built.to_owned()
        } else {
            // A build from a prepared checkout may have a derived commit that
            // the operator's ordinary Git history has never contained.
            let bundle = paths.source_bundle(&set.provenance.source.bundle_hash)?;
            if !bundle.is_file() {
                continue;
            }
            let temp = sinomo_core::storage::scratch::ScratchDirectory::create(scratch, "receipt")
                .map_err(|e| BuildError::Io {
                    path: scratch.display().to_string(),
                    detail: e.to_string(),
                })?;
            let child = temp.path().join("build.git");
            let mut clone = crate::process::noninteractive_command("git");
            clone
                .args(["clone", "--quiet", "--bare", "--"])
                .arg(&bundle)
                .arg(&child);
            checked(clone)?;
            // The build key attests the exact Git revision. Its tree and parent
            // are content addressed even when read from a retained bundle.
            let Some(parent) =
                prepared_parent(&child, &resolve_build_source_commit(&child, built)?)?
            else {
                continue;
            };
            if !contains_source_revision(repo, &parent, revision)? {
                continue;
            }
            verify_generated(&child, built, repo, &parent, temp.path())?;
            parent
        };
        for id in matched {
            sources.insert(id.clone(), original.clone());
        }
    }
    Ok(sources)
}

fn checked(mut cmd: Command) -> Result<()> {
    let output = cmd.output().map_err(|source| BuildError::Io {
        path: "git".into(),
        detail: source.to_string(),
    })?;
    if !output.status.success() {
        return Err(BuildError::Process {
            command: format!(
                "git {}",
                cmd.get_args()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            status: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(())
}

pub(super) fn lock_managed_checkout(repo: &Path) -> Result<fs::File> {
    let parent = repo.parent().ok_or_else(|| BuildError::InvalidValue {
        detail: "managed source has no parent".into(),
    })?;
    fs::create_dir_all(parent).map_err(|source| BuildError::Io {
        path: parent.display().to_string(),
        detail: source.to_string(),
    })?;
    let mut name = repo.file_name().unwrap_or_default().to_owned();
    name.push(".source.lock");
    let path = parent.join(name);
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|source| BuildError::Io {
            path: path.display().to_string(),
            detail: source.to_string(),
        })?;
    fs2::FileExt::lock_exclusive(&file).map_err(|source| BuildError::Io {
        path: format!("managed source {}", repo.display()),
        detail: source.to_string(),
    })?;
    Ok(file)
}

/// Record the source of an explicitly installed module at the exact build
/// revision. An existing, unrelated managed checkout is never replaced.
pub fn remember_module_repository(
    managed: &Path,
    source: &Path,
    revision: &str,
    package: Option<&Path>,
) -> Result<()> {
    if let Some(relative) = package {
        validate_package_path(relative)?;
    }
    let revision = resolve_build_source_commit(source, revision)?;
    let _lock = lock_managed_checkout(managed)?;
    if managed.exists() {
        require_git_repo(managed, "managed module source")?;
        if managed_package_path(managed)?.as_deref() != package {
            return Err(BuildError::InvalidValue {
                detail: "registered package location differs".into(),
            });
        }
        let scratch = sinomo_core::storage::scratch::ScratchDirectory::create(
            managed.parent().expect("locked checkout has parent"),
            "module-source",
        )
        .map_err(|e| BuildError::Io {
            path: managed.display().to_string(),
            detail: e.to_string(),
        })?;
        let plan = ManagedFastForward::plan(managed, source, &revision, scratch.path())?
            .ok_or_else(|| BuildError::InvalidValue {
                detail: "module was deployed from an unrelated repository".into(),
            })?;
        return plan.apply_locked(source);
    }
    let staging = managed.with_extension(format!("install-{}", sinomo_core::Id::generate()));
    let action = || {
        let mut clone = crate::process::noninteractive_command("git");
        clone
            .args([
                "clone",
                "--no-checkout",
                "--no-hardlinks",
                "--config",
                "core.autocrlf=false",
                "--config",
                "core.longpaths=true",
                "--quiet",
                "--",
            ])
            .arg(sinomo_core::local::command_path(source))
            .arg(&staging);
        checked(clone)?;
        run_git(&staging, &["checkout", "--detach", &revision])?;
        remove_all_git_remotes(&staging)?;
        if let Some(path) = package {
            let path = path.to_str().ok_or_else(|| BuildError::InvalidValue {
                detail: "non-Unicode package path".into(),
            })?;
            run_git(
                &staging,
                &[
                    "config",
                    "--local",
                    "sinomo.module-package",
                    &path.replace(std::path::MAIN_SEPARATOR, "/"),
                ],
            )?;
        }
        fs::rename(&staging, managed).map_err(|e| BuildError::Io {
            path: managed.display().to_string(),
            detail: e.to_string(),
        })
    };
    let result = action();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}
/// Resolve the checked-in upstream of a supplied deployment checkout. User
/// commits on top of a snapshot are ordinary source, not generated provenance.
pub fn repository_input_revision(repo: &Path, scratch: &Path) -> Result<String> {
    original_revision_at(repo, &build_source_head(repo)?, scratch)
}

pub fn original_revision_at(repo: &Path, revision: &str, scratch: &Path) -> Result<String> {
    let head = resolve_build_source_commit(repo, revision)?;
    if let Some(parent) = prepared_parent(repo, &head)? {
        verify_generated(repo, &head, repo, &parent, scratch)?;
        Ok(parent)
    } else {
        Ok(head)
    }
}

/// Candidate versions for recovering a pre-registration package from its
/// recorded installation path and content hash.
pub fn package_revisions(repo: &Path, revision: &str, relative: &Path) -> Result<Vec<String>> {
    let revision = resolve_build_source_commit(repo, revision)?;
    let history = run_git_paths(
        repo,
        &["--literal-pathspecs", "log", "--format=%H", &revision, "--"],
        &[relative],
    )?;
    Ok(std::iter::once(revision.clone())
        .chain(
            history
                .lines()
                .filter(|s| *s != revision)
                .map(str::to_owned),
        )
        .collect())
}

pub fn managed_package_path(repo: &Path) -> Result<Option<PathBuf>> {
    if !predicate(
        repo,
        &["config", "--local", "--get", "sinomo.module-package"],
    )? {
        return Ok(None);
    }
    let name = git_one_line(
        repo,
        &["config", "--local", "--get", "sinomo.module-package"],
    )?;
    let path = PathBuf::from(name);
    validate_package_path(&path)?;
    Ok(Some(path))
}

fn validate_package_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(BuildError::InvalidValue {
            detail: "invalid registered module package path".into(),
        });
    }
    Ok(())
}

/// Use a Git tree, never the editor's working files, for a package shipment.
pub fn write_repository_package(
    repo: &Path,
    revision: &str,
    relative: &Path,
    output: &Path,
) -> Result<()> {
    validate_package_path(relative)?;
    let commit = resolve_build_source_commit(repo, revision)?;
    let path = relative
        .to_str()
        .ok_or_else(|| BuildError::InvalidValue {
            detail: "non-Unicode module package path".into(),
        })?
        .replace('\\', "/");
    let tree = if path == "." || path.is_empty() {
        commit
    } else {
        format!("{commit}:{path}")
    };
    let mut cmd = crate::process::noninteractive_command("git");
    cmd.arg("-C").arg(repo);
    match git_one_line(repo, &["cat-file", "-t", &tree])?.as_str() {
        "commit" | "tree" => {
            cmd.args(["archive", "--format=zip", "--output"])
                .arg(output)
                .arg(tree);
        }
        "blob" if relative.extension().is_some_and(|e| e == "zip") => {
            let file = fs::File::create(output).map_err(|e| BuildError::Io {
                path: output.display().to_string(),
                detail: e.to_string(),
            })?;
            cmd.args(["cat-file", "blob", &tree]).stdout(file);
            let result = cmd.status().map_err(|e| BuildError::Io {
                path: "git cat-file".into(),
                detail: e.to_string(),
            })?;
            if result.success() {
                return Ok(());
            } else {
                return Err(BuildError::InvalidValue {
                    detail: "cannot read committed module archive".into(),
                });
            }
        }
        _ => {
            return Err(BuildError::InvalidValue {
                detail: "expected a committed module package directory or ZIP file".into(),
            });
        }
    }
    checked(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn init(path: &Path) {
        fs::create_dir_all(path.join("src")).unwrap();
        run_git(path, &["init", "-q"]).unwrap();
        run_git(path, &["config", "user.name", "Fixture"]).unwrap();
        run_git(path, &["config", "user.email", "fixture@example.test"]).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        )
        .unwrap();
        fs::write(path.join("src/lib.rs"), "pub fn old() {}\n").unwrap();
        fs::write(
            path.join("Cargo.lock"),
            "version = 4\n[[package]]\nname='fixture'\nversion='0.1.0'\n",
        )
        .unwrap();
        commit(path, "original");
    }
    fn commit(repo: &Path, msg: &str) -> String {
        run_git(repo, &["add", "-A"]).unwrap();
        run_git(repo, &["commit", "--no-gpg-sign", "-qm", msg]).unwrap();
        build_source_head(repo).unwrap()
    }
    #[test]
    fn ordinary_checkouts_only_fast_forward_to_the_reviewed_commit() {
        let root = sinomo_testdir::TestDir::new("managed-ff");
        let repo = root.join("repo");
        init(&repo);
        let old = build_source_head(&repo).unwrap();
        let managed = root.join("source/core");
        remember_module_repository(&managed, &repo, &old, None).unwrap();
        assert_eq!(
            rollout_repository_root(&repo.join("src")).unwrap(),
            fs::canonicalize(&repo).unwrap()
        );
        fs::write(repo.join("src/lib.rs"), "pub fn next(){}\n").unwrap();
        let next = commit(&repo, "next");
        let plan = ManagedFastForward::plan(&managed, &repo, &next, &root)
            .unwrap()
            .unwrap();
        fs::write(managed.join("local-draft"), "keep").unwrap();
        assert!(plan.apply(&repo).is_err());
        assert_eq!(build_source_head(&managed).unwrap(), old);
        fs::remove_file(managed.join("local-draft")).unwrap();
        plan.apply(&repo).unwrap();
        assert_eq!(build_source_head(&managed).unwrap(), next);
        assert!(ManagedFastForward::plan(&managed, &repo, &old, &root).is_err());
        run_git(&repo, &["checkout", "--detach", &old]).unwrap();
        fs::write(repo.join("other"), "other").unwrap();
        let divergent = commit(&repo, "diverge");
        assert!(ManagedFastForward::plan(&managed, &repo, &divergent, &root).is_err());
        assert_eq!(build_source_head(&managed).unwrap(), next);
    }
    #[test]
    fn installed_native_receipt_resolves_generated_source_only_for_the_observed_artifact() {
        use crate::{
            BuildArtifactManifest, BuildArtifactSetManifest, BuildKeyInput, BuildOutputRequest,
            BuildPlan, BuildProvenance, BuildTarget, NativeDylibArtifactMetadata,
        };
        let root = sinomo_testdir::TestDir::new("retained-native-source");
        let repo = root.join("module");
        init(&repo);
        let original = build_source_head(&repo).unwrap();
        let snapshot = root.join("prepared");
        crate::prepare_deployment_source(&repo, &snapshot, &[]).unwrap();
        let paths = BuildPaths::new(root.join("data"));
        let input = crate::prepare_build_source(&paths, &snapshot).unwrap();
        let module = sinomo_module::ModuleId::from_legacy_named("fixture.native").unwrap();
        let metadata = NativeDylibArtifactMetadata::new(
            module.clone(),
            "1",
            "fixture",
            "fixture.so",
            "fixture",
        );
        let key = BuildKeyInput {
            source_hash: input.source.build_key_source_hash().into(),
            source_revision: input.source.revision.clone(),
            lockfile_hash: input.lockfile_hash,
            target: BuildTarget::new("linux", "x86_64")
                .unwrap()
                .with_rust_target("x86_64-unknown-linux-gnu")
                .unwrap(),
            profile: "release".into(),
            features: vec![],
            toolchain_fingerprint: "fixture".into(),
            outputs: vec![BuildOutputRequest::native_dylib_module(
                "fixture",
                "fixture",
                "fixture",
                metadata.clone(),
            )],
        };
        let provenance =
            BuildProvenance::from_plan(&BuildPlan::new(input.source, key).unwrap()).unwrap();
        fs::write(root.join("fixture.so"), b"first artifact").unwrap();
        let artifact = BuildArtifactManifest::native_dylib_from_file(
            "fixture",
            "fixture",
            "fixture.so",
            provenance.clone(),
            metadata,
            &root,
        )
        .unwrap();
        let hash = artifact.content_hash.clone();
        let set = BuildArtifactSetManifest::new(provenance, vec![artifact]).unwrap();
        fs::create_dir_all(paths.cache_entry_dir(&set.provenance.build_key)).unwrap();
        sinomo_core::network::write_object_file(
            &paths.cache_manifest(&set.provenance.build_key),
            &set,
        )
        .unwrap();
        fs::write(repo.join("next"), b"next source").unwrap();
        let next = commit(&repo, "update module");
        for (observed, matches) in [(hash, true), (crate::build_content_hash(b"other"), false)] {
            let installed = [(module.clone(), observed)].into_iter().collect();
            let origins = installed_native_build_sources(
                &paths,
                &installed,
                &repo,
                &next,
                &root.join("replay"),
            )
            .unwrap();
            assert_eq!(origins.get(&module), matches.then_some(&original));
        }
    }

    #[test]
    fn generated_baseline_requires_reproducing_the_complete_tree() {
        let root = sinomo_testdir::TestDir::new("verified-origin");
        let repo = root.join("repo");
        init(&repo);
        let old = build_source_head(&repo).unwrap();
        let managed = root.join("prepared");
        let derived = crate::prepare_deployment_source(&repo, &managed, &[]).unwrap();
        fs::create_dir_all(repo.join("nested")).unwrap();
        fs::write(repo.join("new-file"), "new").unwrap();
        let next = commit(&repo, "next");
        assert!(!contains_source_revision(&repo, &derived, &next).unwrap());
        let plan = ManagedFastForward::plan(&managed, &repo, &next, &root.join("verify"))
            .unwrap()
            .unwrap();
        fs::write(managed.join("unreviewed"), "extra").unwrap();
        run_git(&managed, &["add", "unreviewed"]).unwrap();
        run_git(
            &managed,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--amend",
                "--no-edit",
                "--no-gpg-sign",
            ],
        )
        .unwrap();
        assert!(plan.apply(&repo).is_err());
        assert!(ManagedFastForward::plan(&managed, &repo, &next, &root.join("tampered")).is_err());
        run_git(&managed, &["checkout", "--detach", &derived]).unwrap();
        plan.apply(&repo).unwrap();
        assert_eq!(build_source_head(&managed).unwrap(), next);
        assert_eq!(
            git_one_line(
                &managed,
                &["rev-parse", &format!("refs/sinomo/prepared/{derived}")]
            )
            .unwrap(),
            derived
        );
        assert_eq!(
            git_one_line(&managed, &["rev-parse", "HEAD^"]).unwrap(),
            old
        );
    }
}
