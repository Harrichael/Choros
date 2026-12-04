//! Stacked PRs: with `stack.enabled`, sets behind the front get their PRs
//! early, linked into GitHub stacks, so review runs in parallel while
//! merging stays in order.

use super::*;
use crate::state::{ChangeBy, ParkOp, SetStatus};

impl World {
    fn pr(&self, n: u32) -> u64 {
        self.state().sets[&n].pr.as_ref().unwrap_or_else(|| panic!("landing-{n} has no PR")).number
    }

    /// A line of `count` sets, each landed on the one before.
    fn line(&self, count: usize) -> PathBuf {
        let ws = self.workspace("ws");
        for i in 1..=count {
            self.commit(&ws, &format!("f{i}.txt"), &format!("{i}\n"));
            self.land_on_head(&ws).unwrap();
        }
        ws
    }

    /// A reviewer's fix, pushed to a set's branch from elsewhere.
    fn push_fix(&self, n: u32, file: &str, content: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("w");
        let branch = format!("{QUEUE}/landing-{n}");
        git(tmp.path(), &["clone", "--quiet", "--branch", &branch, self.origin.to_str().unwrap(), "w"]);
        std::fs::write(work.join(file), content).unwrap();
        git(&work, &["add", file]);
        git(&work, &["commit", "--quiet", "-m", &format!("review fix {file}")]);
        git(&work, &["push", "--quiet", "origin", &branch]);
    }

    /// `from` merged into a set's branch and pushed, as GitHub's "Update
    /// branch" does, or by hand with `extra` written into the merge.
    fn merge_into(&self, n: u32, from: &str, extra: &[(&str, &str)]) {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("w");
        let branch = format!("{QUEUE}/landing-{n}");
        git(tmp.path(), &["clone", "--quiet", "--branch", &branch, self.origin.to_str().unwrap(), "w"]);
        git(&work, &["merge", "--quiet", "--no-commit", &format!("origin/{from}")]);
        for (file, content) in extra {
            std::fs::write(work.join(file), content).unwrap();
            git(&work, &["add", file]);
        }
        git(&work, &["commit", "--quiet", "--no-edit"]);
        git(&work, &["push", "--quiet", "origin", &branch]);
    }

    fn origin_tip(&self, n: u32) -> String {
        git(&self.origin, &["rev-parse", &format!("{QUEUE}/landing-{n}")])
    }
}

/// Three sets in a line. The first is at the front, on main; the two behind
/// it open at once as PRs on the branch below them, linked bottom to top
/// into one stack, and status calls them stacked.
#[test]
fn a_line_behind_the_front_opens_as_one_stack() {
    let w = World::new();
    w.stack(5);
    w.line(3);

    assert_eq!(w.forge.base_of(w.pr(1)), "main");
    assert_eq!(w.forge.base_of(w.pr(2)), format!("{QUEUE}/landing-1"));
    assert_eq!(w.forge.base_of(w.pr(3)), format!("{QUEUE}/landing-2"));
    assert_eq!(w.forge.stack_of(w.pr(1)), Some(vec![w.pr(1), w.pr(2), w.pr(3)]));
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    let states: Vec<&str> = status.sets.iter().map(|s| s.state).collect();
    assert_eq!(states, ["front", "stacked", "stacked"]);
    assert!(status.sets.iter().all(|s| !s.unlinked));
}

/// A set may list both a set and one built on it, as older lands stored
/// them. It still sits on one set, so it stacks, and after a merge GitHub's
/// rebase of it is taken as usual.
#[test]
fn a_set_listing_a_set_and_one_built_on_it_still_stacks() {
    let w = World::new();
    w.line(3);
    let mut st = w.state();
    st.sets.get_mut(&3).unwrap().deps = vec![Dep::Set(1), Dep::Set(2)];
    w.queue().write_state(&st).unwrap();
    w.stack(5);

    w.pass();
    let one = w.pr(1);
    assert_eq!(w.forge.stack_of(one), Some(vec![one, w.pr(2), w.pr(3)]));

    w.forge.merge(one, MergeMethod::Squash);
    w.pass();
    w.forge.restack(one);
    let report = w.pass();
    assert_eq!(report.adopted, [2, 3]);
    assert!(w.state().sets.values().all(|s| s.park.is_none()));
}

/// The cap counts every open PR in the repo, but holds back only stacking:
/// sets at the front always open. With a cap of 2, a line of three stacks
/// one; three sets with nothing ahead of them all open.
#[test]
fn the_cap_holds_back_stacking_not_the_front() {
    let w = World::new();
    w.stack(2);
    w.line(3);
    let st = w.state();
    assert!(st.sets[&2].pr.is_some());
    assert!(st.sets[&3].pr.is_none(), "the cap is reached");

    let v = World::new();
    v.stack(2);
    for name in ["a", "b", "c"] {
        let ws = v.workspace(name);
        v.commit(&ws, &format!("{name}.txt"), "x\n");
        v.land_with(&ws, Some(vec![]), None).unwrap();
    }
    assert!(v.state().sets.values().all(|s| s.pr.is_some()), "front PRs open past the cap");
}

/// Two sets sit on the front one; only one can continue its stack. The one
/// with more work built on it is the critical path, so it stacks, though
/// it landed later; the other waits for the front, as without stacks.
#[test]
fn the_longest_line_continues_the_stack() {
    let w = World::new();
    w.stack(5);
    let one = w.workspace("one");
    w.commit(&one, "a.txt", "a\n");
    w.land_on_head(&one).unwrap();
    let short = w.workspace("short");
    let long = w.workspace("long");
    // Stacking waits until all three are queued: otherwise the first to
    // land would take the slot before the longer line existed.
    let mut config = w.queue().config;
    config.stack.enabled = false;
    crate::state::write_config(&w.queue().dir().join("queue.toml"), &config).unwrap();
    w.commit(&short, "b.txt", "b\n");
    w.land_with(&short, Some(vec![Dep::Set(1)]), None).unwrap();
    w.commit(&long, "c.txt", "c\n");
    w.land_with(&long, Some(vec![Dep::Set(1)]), None).unwrap();
    w.commit(&long, "d.txt", "d\n");
    w.land_with(&long, Some(vec![Dep::Set(3)]), None).unwrap();
    assert_eq!(w.state().sets[&4].deps, [Dep::Set(3)]);
    w.stack(5);

    w.pass();

    let st = w.state();
    assert!(st.sets[&2].pr.is_none(), "the shorter line waits");
    assert_eq!(w.forge.stack_of(w.pr(1)), Some(vec![w.pr(1), w.pr(3), w.pr(4)]));
}

/// Main moves after the front opens its PR, and the next set is written on
/// the newer main. Stacked on the front's branch, that main would show in
/// its PR as if it were the set's own change, so it is built on the front
/// alone, and its PR shows its own commit.
#[test]
fn a_set_written_on_a_newer_main_stacks_on_the_set_below_alone() {
    let w = World::new();
    w.stack(5);
    let ws = w.line(1);
    w.push_to_main("m.txt", "m\n");
    w.sync(&ws);
    w.commit(&ws, "f2.txt", "2\n");
    w.land_on_head(&ws).unwrap();
    w.pass();

    assert_eq!(w.forge.base_of(w.pr(2)), format!("{QUEUE}/landing-1"));
    let st = w.state();
    assert_eq!(st.sets[&2].base_sha, st.sets[&1].tip);
    assert_eq!(w.file_at(&st.sets[&2].tip, "m.txt"), None);
    assert_eq!(w.own_commits(2), 1);
    assert!(w.pass().resynced.is_empty());
}

/// The same, but the set's own commit changes what the newer main brought,
/// so it can't go on the front alone. It stays private, as without stacks,
/// and opens its PR on main once it reaches the front.
#[test]
fn a_set_that_needs_a_newer_main_stays_private() {
    let w = World::new();
    w.stack(5);
    let ws = w.line(1);
    w.push_to_main("m.txt", "m\n");
    w.sync(&ws);
    w.commit(&ws, "m.txt", "changed\n");
    w.land_on_head(&ws).unwrap();
    let report = w.pass();

    assert!(report.parked.is_empty());
    assert!(w.state().sets[&2].pr.is_none());
    assert!(w.pass().resynced.is_empty());

    w.forge.merge(w.pr(1), MergeMethod::Squash);
    w.pass();
    assert_eq!(w.forge.base_of(w.pr(2)), "main");
}

/// A review fix lands low in the stack. A push of Choros's would cost the
/// PRs above their approvals, and only GitHub's Rebase stack keeps them, so
/// they are left as they are, and status says to press it, once. When
/// someone does, GitHub's rebase is taken as is.
#[test]
fn a_fix_low_in_a_stack_waits_for_rebase_stack() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let before = (w.origin_tip(2), w.origin_tip(3));

    w.push_fix(1, "fix.txt", "fixed\n");
    let report = w.pass();
    assert!(report.resynced.is_empty());
    assert_eq!(report.behind_in_stack, [2]);
    assert_eq!((w.origin_tip(2), w.origin_tip(3)), before);
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    let behind: Vec<bool> = status.sets.iter().map(|s| s.behind_in_stack).collect();
    assert_eq!(behind, [false, true, false]);
    assert!(w.pass().behind_in_stack.is_empty(), "said once");

    w.forge.rebase_stack(w.pr(1));
    let report = w.pass();
    assert_eq!(report.adopted, [2, 3]);
    let st = w.state();
    assert_eq!(st.sets[&3].tip, w.origin_tip(3));
    assert_eq!(w.file_at(&st.sets[&3].tip, "fix.txt").as_deref(), Some("fixed\n"));
    assert_eq!(w.own_commits(3), 1);
    assert!(st.sets.keys().all(|n| crate::graph::behind_in_stack(&st, *n).is_none()));
    assert!(w.pass().resynced.is_empty());
}

/// Someone merges the set below into a stacked PR whose set below moved,
/// as "Update branch" does, adding a test in the merge besides. That is the
/// set brought up to the set below, as Rebase stack would, so it is taken,
/// not parked. When GitHub doesn't restack it after the front merges,
/// Choros replays it as one commit, the test kept.
#[test]
fn update_branch_on_a_stacked_pr_is_taken() {
    let w = World::new();
    w.stack(5);
    w.line(2);
    w.push_fix(1, "fix.txt", "fixed\n");
    w.pass();

    w.merge_into(2, &format!("{QUEUE}/landing-1"), &[("t.txt", "test\n")]);
    let report = w.pass();
    assert_eq!(report.adopted, [2]);
    assert!(report.parked.is_empty());
    let st = w.state();
    assert_eq!(st.sets[&2].tip, w.origin_tip(2));
    assert_eq!(st.sets[&2].base.deps, [(1, st.sets[&1].tip.clone())]);
    assert!(crate::graph::behind_in_stack(&st, 2).is_none());
    assert!(w.pass().resynced.is_empty());

    w.forge.merge(w.pr(1), MergeMethod::Squash);
    w.pass();
    w.age_merge(1, crate::engine::RESTACK_GRACE_SECS);
    let report = w.pass();
    assert_eq!(report.resynced, [2]);
    let tip = w.state().sets[&2].tip.clone();
    assert_eq!(w.file_at(&tip, "fix.txt").as_deref(), Some("fixed\n"));
    assert_eq!(w.file_at(&tip, "t.txt").as_deref(), Some("test\n"));
    assert_eq!(w.file_at(&tip, "f2.txt").as_deref(), Some("2\n"));
    assert_eq!(w.own_commits(2), 1);
}

/// A merge of main, not of the set below, can't be taken that way: the set
/// parks, as before, for someone to push its branch back.
#[test]
fn a_merge_of_main_into_a_stacked_pr_parks() {
    let w = World::new();
    w.stack(5);
    w.line(2);
    w.push_to_main("m.txt", "m\n");

    w.merge_into(2, "main", &[]);
    w.pass();
    assert_eq!(w.state().sets[&2].park.as_ref().map(|p| p.op), Some(ParkOp::PushedMerge));
}

/// A review fix low in the stack clashes with the PR above it. Rebase stack
/// can't resolve that, so there is nothing to wait for: the PR above is
/// re-synced as before, and with no one to resolve it, parks.
#[test]
fn a_fix_low_in_a_stack_that_clashes_is_not_left_for_rebase_stack() {
    let w = World::new();
    w.stack(5);
    w.line(3);

    w.push_fix(1, "f2.txt", "clash\n");
    let report = w.pass();
    assert!(report.behind_in_stack.is_empty());
    assert_eq!(report.parked, [2]);
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    assert!(status.sets.iter().all(|s| !s.behind_in_stack));
}

/// The front is squash-merged. GitHub rebases the stack above on its own,
/// so the pass that sees the merge leaves those branches alone; once
/// GitHub has moved them, they are taken as they are, and the next pass
/// rewrites nothing.
#[test]
fn after_a_merge_github_rebases_the_stack_and_choros_adopts_it() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let (one, two, three) = (w.pr(1), w.pr(2), w.pr(3));
    let before = (w.origin_tip(2), w.origin_tip(3));

    w.forge.merge(one, MergeMethod::Squash);
    let report = w.pass();
    assert_eq!(report.merged, [1]);
    assert!(report.resynced.is_empty(), "GitHub's to move");
    assert_eq!((w.origin_tip(2), w.origin_tip(3)), before);

    w.forge.restack(one);
    let report = w.pass();
    assert_eq!(report.adopted, [2, 3]);
    assert!(report.resynced.is_empty());
    assert_eq!(w.forge.base_of(two), "main");
    assert_eq!(w.own_commits(2), 1, "the merged set's commits are gone");
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    let states: Vec<&str> = status.sets.iter().map(|s| s.state).collect();
    assert_eq!(states, ["merged", "front", "stacked"]);

    let tips = (w.origin_tip(2), w.origin_tip(3));
    let report = w.pass();
    assert!(report.resynced.is_empty() && report.updated_public.is_empty());
    assert_eq!((w.origin_tip(2), w.origin_tip(3)), tips);
    assert_eq!(w.forge.stack_of(three).map(|s| s.len()), Some(3));
}

/// A merge commit, unlike a squash, leaves the front's own commits on main,
/// so the branch GitHub rebases above it may still hold them. That is
/// GitHub's rebase all the same, and is adopted.
#[test]
fn a_stack_rebased_after_a_merge_commit_is_adopted_too() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let one = w.pr(1);

    w.forge.merge(one, MergeMethod::Merge);
    w.pass();
    w.forge.restack(one);
    let report = w.pass();

    assert_eq!(report.adopted, [2, 3]);
    assert!(report.parked.is_empty());
    assert!(w.state().sets.values().all(|s| s.park.is_none()));
}

/// A set's change reaches main some other way, so GitHub's rebase after
/// the front merges leaves its PR with nothing of its own. GitHub counts
/// that PR as merged and rebases the one above straight onto main; the
/// pass takes it all as it is.
#[test]
fn a_pr_emptied_by_githubs_rebase_counts_as_merged() {
    let w = World::new();
    w.stack(5);
    w.line(4);
    let (one, two, three, four) = (w.pr(1), w.pr(2), w.pr(3), w.pr(4));
    w.push_to_main("f2.txt", "2\n");

    w.forge.merge(one, MergeMethod::Squash);
    w.pass();
    w.forge.restack(one);
    let report = w.pass();

    let st = w.state();
    assert_eq!(st.sets[&2].status, SetStatus::Merged);
    assert_eq!(report.adopted, [3, 4]);
    assert!(report.resynced.is_empty());
    assert_eq!(w.forge.base_of(three), "main");
    assert_eq!(w.forge.stack_of(three), Some(vec![one, two, three, four]));
    assert_eq!(w.own_commits(3), 1);
    assert_eq!(st.sets[&4].tip, w.origin_tip(4));
}

/// A review fix on the front does what the set stacked on it did, so
/// replaying that set leaves it empty. GitHub would close its PR and then
/// refuse to merge the stack through it, so it is never pushed: the set
/// folds into the front, which takes on its tasks (labels), and the PR
/// above moves down onto the front, linked again.
#[test]
fn a_set_emptied_mid_stack_folds_into_the_one_below() {
    let w = World::new();
    w.stack(5);
    let ws = w.workspace("ws");
    for i in 1..=3 {
        w.commit(&ws, &format!("f{i}.txt"), &format!("{i}\n"));
        let mut req = w.request(&ws, crate::land::Deps::Head);
        req.labels = vec![format!("task/{i}")];
        req.sessions = vec![format!("session-{i}")];
        w.land_req(&req, None).unwrap();
    }
    let (one, two, three) = (w.pr(1), w.pr(2), w.pr(3));

    w.push_fix(1, "f2.txt", "2\n");
    let report = w.pass();

    let st = w.state();
    assert_eq!(report.folded, [2]);
    assert_eq!(st.sets[&2].status, SetStatus::Dropped);
    assert_eq!(st.sets[&1].labels, ["task/1", "task/2"]);
    let sessions: Vec<&str> = st.sets[&1].sessions.iter().map(|s| s.source.as_str()).collect();
    assert_eq!(sessions, ["session-1", "session-2"]);
    assert_eq!(w.forge.pr_state(&w.origin, two).unwrap(), PrState::Closed);
    assert_eq!(w.forge.base_of(three), format!("{QUEUE}/landing-1"));
    assert_eq!(w.forge.stack_of(three), Some(vec![one, three]));
    assert_eq!(st.sets[&3].deps, [Dep::Set(1)]);
    assert_eq!(w.file_at(&st.sets[&3].tip, "f2.txt").as_deref(), Some("2\n"));
    assert_eq!(st.sets[&3].tip, w.origin_tip(3));
    assert!(git(&w.origin, &["branch", "--list", &format!("{QUEUE}/landing-2")]).is_empty());
}

/// An unlinked PR gets no rebase from GitHub after the set below merges,
/// so Choros replays it onto main; its change already reached main some
/// other way, so nothing is left. Its PR is closed, and it is merged.
#[test]
fn a_stacked_set_emptied_onto_main_is_merged() {
    let w = World::new();
    w.stack(5);
    *w.forge.refuse_links.lock().unwrap() = true;
    w.line(2);
    let two = w.pr(2);
    w.push_to_main("f2.txt", "2\n");

    w.forge.merge(w.pr(1), MergeMethod::Squash);
    let report = w.pass();

    assert_eq!(w.state().sets[&2].status, SetStatus::Merged);
    assert!(report.already_on_main.contains(&2));
    assert_eq!(w.forge.pr_state(&w.origin, two).unwrap(), PrState::Closed);
}

impl World {
    /// Make the merge of `n` look `secs` older than it is.
    fn age_merge(&self, n: u32, secs: u64) {
        let mut st = self.state();
        let seen = st.sets.get_mut(&n).unwrap().merged_seen_at.as_mut().unwrap();
        *seen -= secs;
        self.queue().write_state(&st).unwrap();
    }
}

/// A long stack takes GitHub a while to rebase. However many passes run
/// meanwhile, the PRs above the merge are left alone, and GitHub's pushes
/// are taken when they come.
#[test]
fn a_slow_restack_is_waited_out() {
    let w = World::new();
    w.stack(6);
    w.line(5);
    let one = w.pr(1);
    let before: Vec<String> = (2..=5).map(|n| w.origin_tip(n)).collect();

    w.forge.merge(one, MergeMethod::Squash);
    for _ in 0..3 {
        let report = w.pass();
        assert!(report.resynced.is_empty() && report.updated_public.is_empty());
    }
    assert_eq!((2..=5).map(|n| w.origin_tip(n)).collect::<Vec<_>>(), before);

    w.forge.restack(one);
    let report = w.pass();
    assert_eq!(report.adopted, [2, 3, 4, 5]);
    assert!(w.state().sets.values().all(|s| s.park.is_none()));
}

/// When GitHub hasn't moved the stack within the grace period after the
/// merge, Choros replays it itself; if GitHub's rebase turns up after all,
/// it lands on the same base and is taken, not parked.
#[test]
fn a_stack_github_left_alone_is_replayed_after_the_grace_period() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let one = w.pr(1);
    w.forge.merge(one, MergeMethod::Squash);
    w.pass();
    w.age_merge(1, crate::engine::RESTACK_GRACE_SECS);

    // Main moves on meanwhile, so Choros replays onto a later main than
    // the one GitHub rebases onto.
    w.push_to_main("other.txt", "other\n");
    let report = w.pass();
    assert_eq!(report.resynced, [2, 3]);
    assert_eq!(w.state().sets[&2].base_sha, w.origin_main());
    assert_eq!(w.own_commits(2), 1);

    w.forge.restack(one);
    w.pass();
    assert!(w.state().sets.values().all(|s| s.park.is_none()));
    assert_eq!(w.own_commits(2), 1);
    assert_eq!(w.own_commits(3), 1);
}

/// With nothing merged below it, a rewrite of a stacked set's own commits
/// (a squash, here) is no rebase of GitHub's: it parks, as before stacks.
#[test]
fn a_rewritten_stacked_branch_parks() {
    let w = World::new();
    w.stack(5);
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.commit(&ws, "c.txt", "c\n");
    w.land_on_head(&ws).unwrap();
    assert!(w.state().sets[&2].pr.is_some());

    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("w");
    let branch = format!("{QUEUE}/landing-2");
    git(tmp.path(), &["clone", "--quiet", "--branch", &branch, w.origin.to_str().unwrap(), "w"]);
    git(&work, &["reset", "--quiet", "--soft", "HEAD~2"]);
    git(&work, &["commit", "--quiet", "-m", "b and c"]);
    git(&work, &["push", "--quiet", "--force", "origin", &branch]);
    w.pass();

    assert_eq!(w.state().sets[&2].park.as_ref().map(|p| p.op), Some(ParkOp::Diverged));
}

/// `gh stack link` fails, so the stacked PR sits on its branch unlinked,
/// and status says so. GitHub won't move an unlinked PR when the set below
/// merges, so Choros replays it onto main and points the PR there.
#[test]
fn an_unlinked_pr_is_moved_to_main_by_choros() {
    let w = World::new();
    w.stack(5);
    *w.forge.refuse_links.lock().unwrap() = true;
    w.line(2);
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    assert!(status.sets[1].unlinked);

    w.forge.merge(w.pr(1), MergeMethod::Squash);
    let report = w.pass();

    assert_eq!(report.resynced, [2]);
    assert_eq!(w.forge.base_of(w.pr(2)), "main");
    assert_eq!(w.own_commits(2), 1);
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    assert_eq!(status.sets[1].state, "front");
}

/// A link that failed is retried by the next pass.
#[test]
fn a_failed_link_is_retried() {
    let w = World::new();
    w.stack(5);
    *w.forge.refuse_links.lock().unwrap() = true;
    w.line(2);
    *w.forge.refuse_links.lock().unwrap() = false;

    w.pass();

    assert_eq!(w.forge.stack_of(w.pr(2)), Some(vec![w.pr(1), w.pr(2)]));
}

/// The middle PR of a stack is closed and its set dropped. GitHub keeps a
/// closed PR in its stack and won't move a stacked PR's base, so the stack
/// is dissolved: the PR above moves down onto the front, is replayed
/// without the dropped work, and is linked again; the dropped branch goes
/// last, since GitHub would close a PR still based on it.
#[test]
fn dropping_a_closed_set_mid_stack_mends_the_stack() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let (one, two, three) = (w.pr(1), w.pr(2), w.pr(3));

    w.forge.close(two);
    w.pass();
    assert_eq!(w.state().sets[&2].status, SetStatus::Closed);
    w.drop_set(2);

    let st = w.state();
    assert_eq!(w.forge.base_of(three), format!("{QUEUE}/landing-1"));
    assert_eq!(w.forge.stack_of(three), Some(vec![one, three]));
    assert_eq!(w.file_at(&st.sets[&3].tip, "f2.txt"), None);
    assert_eq!(w.file_at(&st.sets[&3].tip, "f3.txt").as_deref(), Some("3\n"));
    assert_eq!(st.sets[&3].tip, w.origin_tip(3));
    let gone = Command::new("git")
        .arg("-C")
        .arg(&w.origin)
        .args(["rev-parse", "--verify", "--quiet", &format!("{QUEUE}/landing-2")])
        .status()
        .unwrap();
    assert!(!gone.success(), "the dropped branch is deleted");
}

/// A closed PR holds what builds on it, stacked or not, until it is
/// reopened or dropped; and while it is still in GitHub's stack, another
/// set doesn't take its place there beside it.
#[test]
fn a_closed_pr_in_a_stack_holds_its_line() {
    let w = World::new();
    w.stack(5);
    let ws = w.line(3);
    let tip = w.origin_tip(3);
    let other = w.workspace("other");
    w.commit(&other, "g.txt", "g\n");
    w.land_with(&other, Some(vec![Dep::Set(1)]), None).unwrap();
    assert!(w.state().sets[&4].pr.is_none(), "landing-2 holds the stack's next place");

    w.forge.close(w.pr(2));
    w.pass();

    let st = w.state();
    assert_eq!(st.sets[&2].status, SetStatus::Closed);
    assert_eq!(w.origin_tip(3), tip, "landing-3 waits");
    assert!(st.sets[&4].pr.is_none(), "nothing opens beside the closed PR");
    drop(ws);
}

/// Dropping the bottom of a stack: the PR above moves onto main, without
/// the dropped work.
#[test]
fn dropping_the_bottom_of_a_stack_moves_the_next_pr_onto_main() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let (two, three) = (w.pr(2), w.pr(3));

    w.forge.close(w.pr(1));
    w.pass();
    w.drop_set(1);

    let st = w.state();
    assert_eq!(w.forge.base_of(two), "main");
    assert_eq!(w.forge.stack_of(two), Some(vec![two, three]));
    assert_eq!(w.file_at(&st.sets[&2].tip, "f1.txt"), None);
    assert_eq!(w.file_at(&st.sets[&2].tip, "f2.txt").as_deref(), Some("2\n"));
    assert_eq!(st.sets[&2].base_sha, w.origin_main());
    let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
    let states: Vec<&str> = status.sets.iter().filter(|s| s.n != 1).map(|s| s.state).collect();
    assert_eq!(states, ["front", "stacked"]);
}

/// The PR above the dropped bottom changed the dropped work, so it can't
/// be replayed onto main and parks. Its PR stays on the dropped set's
/// branch meanwhile, so that branch stays too: GitHub would close the PR.
#[test]
fn a_dropped_branch_stays_while_a_pr_is_still_based_on_it() {
    let w = World::new();
    w.stack(5);
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "a.txt", "a, more\n");
    w.land_on_head(&ws).unwrap();
    let two = w.pr(2);

    w.forge.close(w.pr(1));
    w.pass();
    w.drop_set(1);

    assert!(w.state().sets[&2].park.is_some());
    assert_eq!(w.forge.pr_state(&w.origin, two).unwrap(), PrState::Open);
    assert!(!git(&w.origin, &["branch", "--list", &format!("{QUEUE}/landing-1")]).is_empty());
}

fn git_is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", a, b])
        .status()
        .unwrap()
        .success()
}

/// GitHub's rebase of a stack moves a set and changes nothing in it. A
/// commit pushed onto the rebased branch before a pass saw the rebase comes
/// in with it, and must be kept as a change to the set, not taken for part
/// of the move.
#[test]
fn a_push_onto_githubs_rebase_is_a_change_to_the_set() {
    let rebased = |pushed: bool| {
        let w = World::new();
        w.stack(5);
        w.line(2);
        let one = w.pr(1);
        w.forge.merge(one, MergeMethod::Squash);
        w.pass();
        w.forge.restack(one);
        if pushed {
            let tmp = tempfile::tempdir().unwrap();
            let work = tmp.path().join("w");
            let branch = format!("{QUEUE}/landing-2");
            git(tmp.path(), &["clone", "--quiet", "--branch", &branch, w.origin.to_str().unwrap(), "w"]);
            std::fs::write(work.join("fix.txt"), "fix\n").unwrap();
            git(&work, &["add", "fix.txt"]);
            git(&work, &["commit", "--quiet", "-m", "a fix"]);
            git(&work, &["push", "--quiet", "origin", &branch]);
        }
        assert_eq!(w.pass().adopted, [2]);
        let set = w.state().sets[&2].clone();
        let change = set.change.clone().unwrap();
        (change.rev, change.by, change.tip == set.tip)
    };
    assert_eq!(rebased(false), (1, ChangeBy::Landed, false));
    assert_eq!(rebased(true), (2, ChangeBy::Pushed, true));
}

/// A queued set without a PR says why, in the queue's own words, so no one
/// has to work the rule out from what the queue did: held by the cap, on two
/// open sets (a PR has one base), needing a newer main than the set below
/// has, or simply behind a set that has no PR yet.
#[test]
fn a_set_without_a_pr_says_why() {
    use crate::opening::Waiting;
    let waiting = |w: &World, n: u32| {
        let status = crate::status::queue_status(&w.trunk, QUEUE).unwrap();
        status.sets.into_iter().find(|s| s.n == n).unwrap().waiting
    };

    let w = World::new();
    w.stack(2);
    w.line(4);
    assert_eq!(waiting(&w, 2), None, "it has its PR");
    assert_eq!(waiting(&w, 3), Some(Waiting::Cap { max_open: 2 }));
    assert_eq!(waiting(&w, 4), Some(Waiting::BelowHasNoPr { on: 3 }));

    let v = World::new();
    v.stack(5);
    for name in ["a", "b"] {
        let ws = v.workspace(name);
        v.commit(&ws, &format!("{name}.txt"), "x\n");
        v.land_with(&ws, Some(vec![]), None).unwrap();
    }
    let c = v.workspace("c");
    v.commit(&c, "c.txt", "c\n");
    v.land_with(&c, Some(vec![Dep::Set(1), Dep::Set(2)]), None).unwrap();
    v.pass();
    assert_eq!(waiting(&v, 3), Some(Waiting::SitsOnMany { on: vec![1, 2] }));

    let u = World::new();
    u.stack(5);
    let ws = u.line(1);
    u.push_to_main("m.txt", "m\n");
    u.sync(&ws);
    u.commit(&ws, "m.txt", "changed\n");
    u.land_on_head(&ws).unwrap();
    u.pass();
    assert_eq!(waiting(&u, 2), Some(Waiting::NotOnBelowTip { on: 1 }));
}

/// The top of a stack is unpublished to wait on less: its PR closes, it is
/// replayed without what it no longer waits on, and its next PR names the
/// closed one. One a PR still sits on can't be, as that PR is built on it.
#[test]
fn unpublishing_the_top_of_a_stack_lets_its_deps_change() {
    let w = World::new();
    w.stack(5);
    w.line(3);
    let (one, two, three) = (w.pr(1), w.pr(2), w.pr(3));

    let refused = crate::admin::set_deps(&w.env(), &w.queue(), 2, vec![Dep::Set(1)], true).unwrap_err();
    assert_eq!(refused.to_string(), "landing-3 has a PR and waits on landing-2; unpublish it first");
    assert!(crate::admin::set_deps(&w.env(), &w.queue(), 3, vec![Dep::Set(2)], true).is_err(), "a change that changes nothing");
    crate::admin::set_deps(&w.env(), &w.queue(), 3, vec![Dep::Set(1)], true).unwrap();

    let st = w.state();
    assert_eq!(w.forge.pr_state(&w.origin, three).unwrap(), PrState::Closed);
    assert!(st.sets[&3].pr.is_none());
    assert_eq!(w.file_at(&st.sets[&3].tip, "f2.txt"), None);
    assert_eq!(w.file_at(&st.sets[&3].tip, "f3.txt").as_deref(), Some("3\n"));
    assert_eq!(w.forge.stack_of(one), Some(vec![one, two]));

    w.forge.merge(one, MergeMethod::Merge);
    w.pass();
    let (_, body, _) = w.forge.pr_text(w.pr(3));
    assert!(body.starts_with(&format!("Replaces #{three}")), "{body}");
}

/// A PR with main merged into it and a reviewer's fix on top is unpublished
/// to wait on another set. The merge only brought main in, so the set is
/// rebuilt from its own commits: the fix is still a commit of its own.
#[test]
fn unpublishing_a_pr_with_main_merged_in_keeps_its_commits() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    let other = w.workspace("other");
    w.commit(&other, "b.txt", "b\n");
    w.land_with(&other, Some(vec![]), None).unwrap();
    w.push_to_main("m.txt", "m\n");
    w.merge_into(1, "main", &[]);
    w.push_fix(1, "a.txt", "a, fixed\n");
    w.pass();

    crate::admin::set_deps(&w.env(), &w.queue(), 1, vec![Dep::Set(2)], true).unwrap();

    let st = w.state();
    let log = git(&w.origin, &["log", "--format=%s", &format!("{}..{}", st.sets[&1].base_sha, st.sets[&1].tip)]);
    assert_eq!(log, "review fix a.txt\nwrite a.txt");
    assert_eq!(w.file_at(&st.sets[&1].tip, "b.txt").as_deref(), Some("b\n"));
}
