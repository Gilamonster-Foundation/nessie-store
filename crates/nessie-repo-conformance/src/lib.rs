//! Generic conformance suite for [`Repo`] implementations.
//!
//! Every implementation of a volume's history must behave the same at the
//! contract level: workspaces are isolated, the trunk is linear, a conflict is
//! recorded with its sides and blocks nobody, and the operation log grows only when something
//! changed. This harness asserts that, so each implementation is checked
//! against one shared definition, as `nessie-backend-conformance` does for the
//! volume trait stack.
//!
//! Suites panic with a descriptive message on the first violation. Call
//! [`run_all`] from a `#[test]` in the implementation's crate:
//!
//! ```no_run
//! # use nessie_repo::Repo;
//! # use nessie_repo_conformance::Volumes;
//! struct MyVolumes;
//! impl Volumes for MyVolumes {
//!     fn create(&self) -> Box<dyn Repo> { unimplemented!() }
//!     fn reopen(&self, repo: Box<dyn Repo>) -> Box<dyn Repo> { repo }
//! }
//! nessie_repo_conformance::run_all(&MyVolumes);
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod concurrency;
mod conflicts;
mod diff;
mod files;
mod history;
mod reconcile;
mod submit;
mod support;

use nessie_repo::Repo;

/// How the suite gets volumes from the implementation under test.
pub trait Volumes {
    /// Create a new, empty volume: a trunk of one commit with no files, and no
    /// workspaces. Each call returns a different volume.
    fn create(&self) -> Box<dyn Repo>;

    /// Close `repo` and open the same volume again from what it stored, as a
    /// restarted server would. An implementation with nothing stored returns
    /// `repo` unchanged.
    fn reopen(&self, repo: Box<dyn Repo>) -> Box<dyn Repo>;
}

/// Run every [`Repo`] conformance suite. Panics on the first violation with a
/// message naming the broken rule.
pub fn run_all(volumes: &dyn Volumes) {
    history::a_new_volume_has_one_commit_and_no_workspaces(volumes);
    history::opening_a_workspace_creates_it_once(volumes);
    files::written_files_read_back(volumes);
    files::workspaces_are_isolated(volumes);
    files::remove_and_rename_move_whole_subtrees(volumes);
    files::bad_edits_are_refused_and_change_nothing(volumes);
    files::saving_rewrites_the_working_copy_in_place(volumes);
    history::finish_seals_a_pending_change(volumes);
    history::landing_is_a_checked_fast_forward(volumes);
    history::rebased_workspaces_land_in_a_line(volumes);
    history::finishing_twice_before_landing_folds(volumes);
    conflicts::a_conflict_is_recorded_and_blocks_nobody(volumes);
    conflicts::a_conflict_keeps_what_each_side_held(volumes);
    conflicts::a_side_can_hold_nothing_or_a_link(volumes);
    conflicts::saving_a_clean_file_resolves_and_lands(volumes);
    reconcile::keeping_both_lands_the_change_and_then_the_verdict(volumes);
    reconcile::a_verdict_can_take_either_side(volumes);
    reconcile::a_verdict_moves_what_each_side_held(volumes);
    reconcile::a_reconcile_that_cannot_settle_changes_nothing(volumes);
    submit::a_submitted_change_lands_on_a_trunk_that_moved(volumes);
    submit::a_path_changed_on_both_sides_conflicts(volumes);
    submit::a_later_change_builds_on_an_earlier_one(volumes);
    submit::a_busy_workspace_and_a_bad_change_are_refused(volumes);
    diff::a_diff_names_every_path_that_differs(volumes);
    diff::a_diff_reports_files_not_directories(volumes);
    diff::a_commit_reads_the_same_after_the_trunk_moves(volumes);
    diff::an_unknown_commit_is_refused(volumes);
    history::state_survives_a_reopen(volumes);
    history::only_changes_are_logged(volumes);
    history::pruning_keeps_everything_but_old_operations(volumes);
    concurrency::concurrent_callers_are_serialized(volumes);
}
