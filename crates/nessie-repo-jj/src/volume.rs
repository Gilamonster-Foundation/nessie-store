//! One open volume: the loaded jj repository and the steps every operation
//! shares. Creating and opening a volume live here too.

use crate::JjConfig;
use jj_lib::backend::{CommitId, Signature, Timestamp};
use jj_lib::commit::Commit;
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::default_backend_factories::{
    default_backend_factories, default_store_initializers, git_backend_initializer,
};
use jj_lib::git::{self, GitImportOptions, GitRefKind};
use jj_lib::git_backend::GitBackend;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, WorkspaceNameBuf};
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo as _};
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::store_factories::StoreInitializers;
use jj_lib::transaction::Transaction;
use nessie_repo::{self as api, RepoError, WorkspaceId};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) type Result<T> = std::result::Result<T, RepoError>;

/// An error with its causes, as one line.
fn causes(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}

/// Turn a storage error into the contract's error, keeping its causes.
pub(crate) fn backend(err: impl Error) -> RepoError {
    RepoError::Backend(causes(&err))
}

pub(crate) fn commit_id(id: &CommitId) -> api::CommitId {
    api::CommitId::from_bytes(id.as_bytes())
}

pub(crate) fn commit_ref(commit: &Commit) -> api::CommitRef {
    api::CommitRef {
        change: api::ChangeId::from_bytes(commit.change_id().as_bytes()),
        commit: commit_id(commit.id()),
    }
}

/// A commit's first parent. Every commit a volume holds has one: only jj's
/// root commit has none, and nothing here hands that out.
pub(crate) fn first_parent(commit: &Commit) -> Result<&CommitId> {
    commit
        .parent_ids()
        .first()
        .ok_or_else(|| RepoError::Backend(format!("commit {} has no parent", commit.id())))
}

/// The jj workspace that is this workspace.
pub(crate) fn workspace_name(id: &WorkspaceId) -> WorkspaceNameBuf {
    WorkspaceNameBuf::from(id.to_string())
}

/// The bookmark that follows a workspace's working copy.
pub(crate) fn bookmark(id: &WorkspaceId) -> String {
    format!("clients/{id}")
}

pub(crate) struct Volume {
    pub(crate) config: JjConfig,
    dir: PathBuf,
    settings: UserSettings,
    /// The repository as of the last operation. This thread is the only
    /// writer, so it is always the head.
    pub(crate) repo: Arc<ReadonlyRepo>,
    /// Operations committed since the repository was last loaded from disk.
    pub(crate) committed: usize,
}

fn settings(config: &JjConfig) -> Result<UserSettings> {
    let mut layer = ConfigLayer::empty(ConfigSource::CommandArg);
    let values = [
        ("user.name", &config.committer_name),
        ("user.email", &config.committer_email),
        // jj writes these into every operation. Its defaults are the machine's
        // host name and the account running the server, which do not belong in
        // a volume that is copied elsewhere.
        ("operation.username", &config.committer_name),
        ("operation.hostname", &"localhost".to_owned()),
    ];
    for (name, value) in values {
        layer.set_value(name, value.as_str()).map_err(backend)?;
    }
    let mut stacked = StackedConfig::with_defaults();
    stacked.add_layer(layer);
    // No home directory: nothing in a server's settings should expand `~`.
    UserSettings::from_config_and_home_dir(stacked, None).map_err(backend)
}

async fn load(settings: &UserSettings, dir: &Path) -> Result<Arc<ReadonlyRepo>> {
    default_backend_factories()
        .load_repo(settings, &dir.join("jj"))
        .map_err(backend)?
        .load_at_head(None)
        .await
        .map_err(backend)
}

/// A bare git repository needs only this much: a `HEAD`, a config, and the
/// object and reference directories. Written here so that creating a volume
/// needs no `git` executable.
fn create_bare_git(git_dir: &Path, trunk: &str) -> std::io::Result<()> {
    fs::create_dir_all(git_dir.join("objects"))?;
    fs::create_dir_all(git_dir.join("refs/heads"))?;
    fs::write(
        git_dir.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
    )?;
    attach_head(git_dir, trunk)
}

/// Point git's `HEAD` at the trunk. jj detaches `HEAD` whenever it moves the
/// branch `HEAD` names, which suits a checkout. A bare repository that others
/// clone needs `HEAD` to keep following the trunk, so it is put back.
fn attach_head(git_dir: &Path, trunk: &str) -> std::io::Result<()> {
    let fresh = git_dir.join("HEAD.new");
    fs::write(&fresh, format!("ref: refs/heads/{trunk}\n"))?;
    fs::rename(fresh, git_dir.join("HEAD"))
}

/// Move the trunk's git reference to where the trunk bookmark is in `repo`.
/// jj compares the reference against the value it last saw before swapping
/// it, and no other name is exported.
fn export_trunk(repo: &mut MutableRepo, trunk: &str) -> Result<()> {
    let stats = git::export_some_refs(repo, |kind, symbol| {
        matches!(kind, GitRefKind::Bookmark) && symbol.name.as_str() == trunk
    })
    .map_err(backend)?;
    match stats.failed_bookmarks.first() {
        None => Ok(()),
        Some((_, reason)) => Err(RepoError::Backend(format!(
            "git did not take the new trunk: {}",
            causes(reason)
        ))),
    }
}

impl Volume {
    pub(crate) async fn init(dir: PathBuf, config: JjConfig) -> Result<Self> {
        let (git_dir, jj_dir) = (dir.join("git"), dir.join("jj"));
        if git_dir.exists() || jj_dir.exists() {
            return Err(RepoError::Backend(format!(
                "{} already holds a volume",
                dir.display()
            )));
        }
        create_bare_git(&git_dir, &config.trunk).map_err(backend)?;
        fs::create_dir_all(&jj_dir).map_err(backend)?;
        let settings = settings(&config)?;
        // The path is relative to jj's store directory, `jj/store`, so the
        // volume can be moved as a whole.
        let git_backend = git_backend_initializer(|git_settings, store_path| {
            GitBackend::init_external(git_settings, store_path, Path::new("../../git"))
        });
        let repo = StoreInitializers {
            backend: &git_backend,
            ..default_store_initializers()
        }
        .init_repo(
            &settings,
            &jj_dir,
            signer_from_settings(&settings).map_err(backend)?,
        )
        .await
        .map_err(backend)?;

        let store = repo.store().clone();
        let mut tx = repo.start_transaction();
        let first = tx
            .repo_mut()
            .new_commit(
                vec![store.root_commit_id().clone()],
                store.empty_merged_tree(),
            )
            .set_description("create volume")
            .write()
            .await
            .map_err(backend)?;
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(&config.trunk),
            RefTarget::normal(first.id().clone()),
        );
        export_trunk(tx.repo_mut(), &config.trunk)?;
        let repo = tx.commit("create volume").await.map_err(backend)?;
        attach_head(&git_dir, &config.trunk).map_err(backend)?;
        Ok(Self {
            config,
            dir,
            settings,
            repo,
            committed: 0,
        })
    }

    pub(crate) async fn open(dir: PathBuf, config: JjConfig) -> Result<Self> {
        if !dir.join("jj").is_dir() {
            return Err(RepoError::Backend(format!(
                "{} holds no volume",
                dir.display()
            )));
        }
        let settings = settings(&config)?;
        let repo = load(&settings, &dir).await?;
        let mut volume = Self {
            config,
            dir,
            settings,
            repo,
            committed: 0,
        };
        volume.follow_git().await?;
        volume.trunk()?;
        attach_head(&volume.dir.join("git"), &volume.config.trunk).map_err(backend)?;
        Ok(volume)
    }

    /// Take the trunk from git if git has it somewhere else.
    ///
    /// A landing moves the git reference first and records the operation
    /// second. A process that stops in between leaves git one commit ahead,
    /// and every later landing would then fail its compare-and-swap. Reading
    /// git's value on open completes that landing instead.
    async fn follow_git(&mut self) -> Result<()> {
        let options = GitImportOptions {
            abandon_unreachable_commits: false,
            record_synthetic_predecessors: false,
            remote_auto_track_bookmarks: HashMap::new(),
        };
        let mut tx = self.repo.start_transaction();
        git::import_refs(tx.repo_mut(), &options)
            .await
            .map_err(backend)?;
        if tx.repo().has_changes() {
            self.commit(tx, "follow the trunk in git".to_owned())
                .await?;
        }
        Ok(())
    }

    /// Publish `tx` as one operation, and load the repository again from disk
    /// once enough operations have gone through this loaded copy.
    pub(crate) async fn commit(&mut self, tx: Transaction, description: String) -> Result<()> {
        self.repo = tx.commit(description).await.map_err(backend)?;
        self.committed += 1;
        if self.config.reopen_every > 0 && self.committed >= self.config.reopen_every {
            self.reload().await?;
        }
        Ok(())
    }

    pub(crate) async fn reload(&mut self) -> Result<()> {
        self.repo = load(&self.settings, &self.dir).await?;
        self.committed = 0;
        Ok(())
    }

    pub(crate) fn trunk(&self) -> Result<CommitId> {
        self.repo
            .view()
            .get_local_bookmark(RefName::new(&self.config.trunk))
            .as_normal()
            .cloned()
            .ok_or_else(|| {
                RepoError::Backend(format!("the volume has no trunk {:?}", self.config.trunk))
            })
    }

    /// Record the trunk at `target`: move the git reference, and only if git
    /// took it, commit the operation. A refusal leaves the transaction unused,
    /// so the trunk here never runs ahead of git.
    pub(crate) async fn move_trunk(
        &mut self,
        target: &CommitId,
        description: String,
    ) -> Result<()> {
        let mut tx = self.repo.start_transaction();
        self.point_trunk(tx.repo_mut(), target)?;
        self.commit(tx, description).await
    }

    /// Point the trunk at `target` inside a transaction, and export it to git.
    pub(crate) fn point_trunk(&self, repo: &mut MutableRepo, target: &CommitId) -> Result<()> {
        repo.set_local_bookmark_target(
            RefName::new(&self.config.trunk),
            RefTarget::normal(target.clone()),
        );
        let exported = export_trunk(repo, &self.config.trunk);
        // jj detached `HEAD` on the way, whether or not git took the trunk.
        // `HEAD` is a convenience for git clients: the landing stands or falls
        // without it, and the next landing or open writes it again.
        drop(attach_head(&self.dir.join("git"), &self.config.trunk));
        exported
    }

    /// Whether `signature` is the server's own identity.
    pub(crate) fn is_server(&self, signature: &Signature) -> bool {
        signature.name == self.config.committer_name
            && signature.email == self.config.committer_email
    }

    /// The signature a workspace's commits are authored with.
    pub(crate) fn author(&self, id: &WorkspaceId) -> Signature {
        Signature {
            name: id.login().to_owned(),
            email: format!("{}@{}", id.login(), self.config.author_email_domain),
            timestamp: Timestamp::now(),
        }
    }
}
