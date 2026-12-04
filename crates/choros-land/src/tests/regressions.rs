//! Stories that once went wrong (found in review), kept so they stay right.

use super::*;
use crate::state::{ParkOp, SetStatus};

fn rebase_continue(repo: &Path) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_EDITOR", "true")
        .args(["rebase", "--continue"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A land whose sync conflicts stops and says to resolve and land again.
/// Doing exactly that — even after the set the workspace built on was
/// squash-merged — lands the new work, not an error about rewritten history.
#[test]
fn a_sync_conflict_resolved_by_hand_then_lands() {
    let w = World::new();
    let ws = w.workspace("ws");
    let repo = ws.join(REPO);
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);
    w.pass();
    w.push_to_main("b.txt", "main-b\n");
    w.commit(&ws, "b.txt", "mine-b\n");

    let err = w.land_on_head(&ws).unwrap_err();
    assert!(err.to_string().contains("rebase --continue"), "{err}");
    std::fs::write(repo.join("b.txt"), "merged\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    rebase_continue(&repo);

    w.land_on_head(&ws).unwrap();
    let st = w.state();
    assert_eq!(w.own_commits(2), 1);
    assert_eq!(w.file_at(&st.sets[&2].tip, "b.txt").as_deref(), Some("merged\n"));
}

/// A landing folder's branch is already a landing-set. Landing from inside
/// it is refused rather than sending the PR's commits around the queue.
#[test]
fn landing_from_a_landing_folder_is_refused() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    let landing = w.land_on_head(&ws).unwrap().landed[0].landing.clone().unwrap();
    let lrepo = landing.join(REPO);
    std::fs::write(lrepo.join("a.txt"), "a, reviewed\n").unwrap();
    git(&lrepo, &["commit", "--quiet", "-am", "review fix"]);

    let req = LandRequest {
        cwd: lrepo,
        mode: LandMode::Continue,
        deps: crate::land::Deps::Head,
        force: false,
        title: None,
        body: None,
        labels: Vec::new(),
        priority: None,
        sessions: Vec::new(),
        env_session: None,
        session_process: None,
    };
    let err = w.land_req(&req, None).unwrap_err();
    assert!(err.to_string().contains("push review fixes"), "{err}");
    assert_eq!(w.file_at(&w.origin_main(), "a.txt"), None);
}

/// When the workspace's own earlier set leaves the merge head (its PR was
/// closed), the next land must not carry that set's commits along as its own.
#[test]
fn landing_after_ones_own_set_closed_leaves_its_commits_out() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.forge.close(w.state().sets[&1].pr.as_ref().unwrap().number);
    w.pass();

    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    let st = w.state();
    assert_eq!(w.own_commits(2), 1);
    assert_eq!(w.file_at(&st.sets[&2].tip, "a.txt"), None);
    assert_eq!(w.file_at(&st.sets[&2].tip, "b.txt").as_deref(), Some("b\n"));
}

/// A re-sync's push reaches origin, then the process dies before saving.
/// The journal entry written before the push lets the next pass keep the
/// pushed tip instead of mistaking it for someone else's rewrite.
#[test]
fn a_crash_after_a_push_keeps_the_pushed_tip() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);
    {
        let env = w.env();
        let q = w.queue();
        let mut work = crate::engine::Work::begin(&q, env.agent, None, true).unwrap().unwrap();
        work.observe_prs(env.forge, &mut Default::default()).unwrap();
        let spec = work.desired_base(2).unwrap();
        assert!(work.resync(2, spec).unwrap());
        // dies here, never saving
    }

    w.pass();
    let st = w.state();
    assert!(st.sets[&2].park.is_none());
    assert!(st.sets[&2].pending.is_none());
    assert_eq!(st.sets[&2].base_sha, w.origin_main());
    assert!(st.sets[&2].pr.is_some());
}

/// origin refusing one push holds that set back, not the queue: the rest of
/// the pass runs, and the next pass gets the push through.
#[test]
fn a_refused_push_holds_back_one_set_only() {
    let w = World::new();
    let ws = w.workspace("ws");
    for f in ["a", "b", "c"] {
        w.commit(&ws, &format!("{f}.txt"), &format!("{f}\n"));
        w.land_on_head(&ws).unwrap();
    }
    let hook = w.origin.join("hooks/pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\nwhile read o n r; do [ \"$r\" = refs/heads/appq/landing-2 ] && exit 1; done\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);

    let report = w.pass();
    assert_eq!(report.push_failed, [2]);
    assert_eq!(w.state().repos[REPO].merge_head.as_ref().unwrap().composition.main, w.origin_main());

    std::fs::remove_file(&hook).unwrap();
    w.pass();
    let st = w.state();
    assert_eq!(st.sets[&2].remote.as_ref(), Some(&st.sets[&2].tip));
    assert!(st.sets[&2].pr.is_some());
}

/// A merge commit pushed onto a private set (a pull that merged, in its
/// landing folder) cannot be replayed with the set; the set parks instead
/// of breaking every later pass.
#[test]
fn a_merge_pushed_to_a_private_set_parks_it() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    let second = w.land_on_head(&ws).unwrap().landed[0].landing.clone().unwrap().join(REPO);
    w.push_to_main("c.txt", "c\n");
    git(&second, &["fetch", "--quiet", "origin"]);
    git(&second, &["merge", "--quiet", "--no-edit", "origin/main"]);
    git(&second, &["push", "--quiet"]);

    w.pass();
    assert_eq!(w.state().sets[&2].park.as_ref().map(|p| p.op), Some(ParkOp::PushedMerge));
    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);
    w.pass();
}

/// Declining to resolve leaves no trace of an agent session that was never
/// started, so the next resolve does not try to resume a ghost.
#[test]
fn declining_a_resolution_records_no_agent_session() {
    struct Declines;
    impl ConflictHandler for Declines {
        fn resolve(&mut self, _c: &Conflict) -> Result<Handled> {
            Ok(Handled::Declined)
        }
    }
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "mine\n");
    w.land_on_head(&ws).unwrap();
    w.push_to_main("a.txt", "theirs\n");
    w.pass();
    crate::admin::sync(&w.env(), &w.queue(), Some(&mut Declines)).unwrap();
    assert!(w.state().repos[REPO].agent.is_none());
}

/// From inside a session (no terminal), landing a fork behind a set it clashes
/// with moves the workspace onto that set for the session to resolve; done,
/// the same land goes through.
#[test]
fn a_fork_landed_behind_a_clash_without_a_terminal() {
    let w = World::new();
    let one = w.workspace("one");
    let two = w.workspace("two");
    w.commit(&one, "README", "one\n");
    w.land_with(&one, Some(vec![]), None).unwrap();
    w.commit(&two, "README", "two\n");

    let err = w
        .land_with(&two, Some(vec![]), None)
        .unwrap_err();
    assert!(err.to_string().contains("rebase --continue"), "{err}");
    let repo = two.join(REPO);
    std::fs::write(repo.join("README"), "one, then two\n").unwrap();
    git(&repo, &["add", "README"]);
    rebase_continue(&repo);

    w.land_with(&two, Some(vec![]), None).unwrap();
    let st = w.state();
    let n = *st.sets.keys().max().unwrap();
    assert!(st.sets[&n].deps.contains(&Dep::Set(1)));
    assert_eq!(w.own_commits(n), 1);
    assert_eq!(w.file_at(&st.sets[&n].tip, "README").as_deref(), Some("one, then two\n"));
}

/// A closed PR needs a decision, so the prompt says so.
#[test]
fn the_prompt_flags_a_closed_pr() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.forge.close(w.state().sets[&1].pr.as_ref().unwrap().number);
    w.pass();
    assert_eq!(crate::status::prompt_token(&ws.join(REPO)), "!resolve");
}

/// A workspace bound after it already had work shows ⇣sync; `choros repo sync`
/// clears it even when no rebase turns out to be needed.
#[test]
fn a_sync_with_nothing_to_move_still_clears_the_prompt() {
    let w = World::new();
    choros_core::choros::create(&w.trunk, "ws", &[REPO.to_string()], &()).unwrap();
    let ws = w.trunk.join("ws");
    w.commit(&ws, "a.txt", "a\n");
    crate::land::bind(&w.env(), &ws, REPO, Some(QUEUE)).unwrap();
    assert_eq!(crate::status::prompt_token(&ws.join(REPO)), "⇣sync");
    crate::land::sync_workspace(&w.env(), &ws.join(REPO)).unwrap();
    assert_eq!(crate::status::prompt_token(&ws.join(REPO)), "");
}

/// A closed PR reopened on GitHub returns to the queue, and what was waiting
/// behind it comes back into the merge head.
#[test]
fn a_reopened_pr_brings_its_subtree_back() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    let pr = w.state().sets[&1].pr.as_ref().unwrap().number;
    w.forge.close(pr);
    w.pass();
    w.forge.reopen(pr);
    w.pass();
    let st = w.state();
    assert_eq!(st.sets[&1].status, SetStatus::Queued);
    assert!(w.file_at(&st.repos[REPO].merge_head.as_ref().unwrap().sha, "b.txt").is_some());
}

/// Three sets in a line, each squash-merged in turn, arrive on main intact.
#[test]
fn a_chain_of_three_squash_merges_cleanly() {
    let w = World::new();
    let ws = w.workspace("ws");
    for f in ["a", "b", "c"] {
        w.commit(&ws, &format!("{f}.txt"), &format!("{f}\n"));
        w.land_on_head(&ws).unwrap();
    }
    for n in 1..=3 {
        let pr = w.state().sets[&n].pr.as_ref().expect("at the front").number;
        w.forge.merge(pr, MergeMethod::Squash);
        w.pass();
        if n < 3 {
            assert_eq!(w.own_commits(n + 1), 1);
        }
    }
    let main = w.origin_main();
    for f in ["a", "b", "c"] {
        assert_eq!(w.file_at(&main, &format!("{f}.txt")).as_deref(), Some(&*format!("{f}\n")));
    }
    assert_eq!(w.state().repos[REPO].merge_head.as_ref().unwrap().sha, main);
}

/// A pass opens a PR and dies before saving. GitHub refuses a second PR for
/// the same branch, so the next pass must find and adopt the one it opened.
#[test]
fn a_crash_after_opening_a_pr_adopts_it() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);
    {
        let q = w.queue();
        let mut work = crate::engine::Work::begin(&q, &w.agent, None, true).unwrap().unwrap();
        assert_eq!(work.pass(&w.forge).unwrap().opened, [2]);
        // dies here, never saving
    }

    let report = w.pass();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let pr = w.state().sets[&2].pr.as_ref().unwrap().number;
    assert_eq!(Some(pr), w.forge.pr_for("appq/landing-2"));
}

/// The queue recorded a land but the process died before the workspace did.
/// Landing again finds nothing new rather than queueing the commits twice.
#[test]
fn a_crash_between_the_two_saves_does_not_land_twice() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    let file = ws.join(crate::workspace::LANDING_FILE);
    let before = std::fs::read_to_string(&file).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    std::fs::write(&file, before).unwrap();

    let _ = w.land_on_head(&ws);
    assert_eq!(w.state().sets.len(), 2);
}

/// Main moving on by itself is no reason to rewrite private sets: that
/// would force-push every queued branch and rerun its CI for nothing.
#[test]
fn main_moving_alone_rewrites_no_private_set() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    w.push_to_main("x.txt", "x\n");
    assert!(w.pass().resynced.is_empty());
}

/// A set that comes to clash with another at the front, with no one to
/// resolve the merge head, parks only itself; an unrelated land goes ahead
/// on a merge head without it, and is not the one parked for building on
/// the other.
#[test]
fn a_merge_head_clash_parks_the_fork_not_the_queue() {
    let w = World::new();
    let one = w.workspace("one");
    let two = w.workspace("two");
    let three = w.workspace("three");
    w.commit(&one, "README", "one\n");
    w.land_on_head(&one).unwrap();
    w.clash_beside(&two, writes("README", "two\n"));
    let st = w.state();
    let fork = *st.sets.keys().max().unwrap();
    assert_eq!(st.sets[&fork].park.as_ref().map(|p| p.op), Some(ParkOp::MergeHead));

    w.commit(&three, "c.txt", "c\n");
    w.land_on_head(&three).unwrap();
    let st = w.state();
    let mh = &st.repos[REPO].merge_head.as_ref().unwrap().sha;
    assert_eq!(w.file_at(mh, "README").as_deref(), Some("one\n"));
    assert!(w.file_at(mh, "c.txt").is_some());

    let mut h = Scripted {
        content: [("README".to_string(), "one and two\n".to_string())].into(),
        ..Default::default()
    };
    w.resolve(&mut h);
    let st = w.state();
    assert!(st.sets[&fork].park.is_none());
    assert_eq!(
        w.file_at(&st.repos[REPO].merge_head.as_ref().unwrap().sha, "README").as_deref(),
        Some("one and two\n")
    );
}

/// A set parked out of the merge head still follows what it builds on. When
/// that is squash-merged, the set is replayed onto main; left on the old
/// tip, it would clash with main in every merge-head build and stay parked.
#[test]
fn a_set_parked_out_of_the_merge_head_follows_its_base() {
    let w = World::new();
    let a = w.workspace("a");
    let c = w.workspace("c");
    w.commit(&a, "a.txt", "a\n");
    w.land_on_head(&a).unwrap();
    let b = w.workspace("b");
    w.commit(&c, "README", "c\n");
    w.land_with(&c, Some(vec![]), None).unwrap();
    w.commit(&b, "a.txt", "a, then b\n");
    w.land_with(&b, Some(vec![Dep::Set(1)]), None).unwrap();
    w.push_onto(3, writes("README", "b\n"));
    w.pass();
    assert_eq!(w.state().sets[&3].park.as_ref().map(|p| p.op), Some(ParkOp::MergeHead));

    w.forge.merge(w.state().sets[&1].pr.as_ref().unwrap().number, MergeMethod::Squash);
    w.pass();
    let st = w.state();
    assert_eq!(st.sets[&3].base.deps, vec![]);
    assert_eq!(st.sets[&3].base.main, Some(w.origin_main()));
    assert_eq!(w.file_at(&st.sets[&3].tip, "a.txt").as_deref(), Some("a, then b\n"));
}

/// Resolving a clash judges only the resolution. Whitespace git would flag
/// in what the sets themselves bring (here, a file ending in a blank line)
/// is theirs to keep, not a sign of a botched resolve.
#[test]
fn a_resolution_is_not_judged_by_the_sets_own_whitespace() {
    let w = World::new();
    let one = w.workspace("one");
    let two = w.workspace("two");
    w.commit(&one, "README", "one\n");
    w.land_on_head(&one).unwrap();
    w.commit(&two, "schema.sql", "create table t;\n\n");
    w.clash_beside(&two, writes("README", "two\n"));

    let mut h = Scripted {
        content: [("README".to_string(), "one and two\n".to_string())].into(),
        ..Default::default()
    };
    w.resolve(&mut h);
    let st = w.state();
    assert!(st.sets[&2].park.is_none());
    let mh = &st.repos[REPO].merge_head.as_ref().unwrap().sha;
    assert_eq!(w.file_at(mh, "README").as_deref(), Some("one and two\n"));
    assert_eq!(w.file_at(mh, "schema.sql").as_deref(), Some("create table t;\n\n"));
}

/// A resolution that leaves conflict markers in is refused.
#[test]
fn a_resolution_with_markers_left_is_refused() {
    let w = World::new();
    let one = w.workspace("one");
    let two = w.workspace("two");
    w.commit(&one, "README", "one\n");
    w.land_on_head(&one).unwrap();
    w.clash_beside(&two, writes("README", "two\n"));

    let mut h = Scripted {
        content: [("README".to_string(), "<<<<<<< HEAD\none\n=======\ntwo\n>>>>>>> two\n".to_string())].into(),
        ..Default::default()
    };
    let err = crate::admin::sync(&w.env(), &w.queue(), Some(&mut h)).unwrap_err();
    assert!(err.to_string().contains("conflict markers left"), "{err}");
    let st = w.state();
    assert_eq!(w.file_at(&st.repos[REPO].merge_head.as_ref().unwrap().sha, "README").as_deref(), Some("one\n"));
}

/// Main clashes with a set at the front, and no one resolves it in the
/// pass, so the set parks. Someone merges main in by hand and pushes: that
/// is the resolution, and the park goes, freeing the sets above it.
#[test]
fn main_merged_into_a_public_set_by_hand_clears_its_park() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "README", "mine\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    w.push_to_main("README", "theirs\n");
    w.pass();
    assert_eq!(w.state().sets[&1].park.as_ref().map(|p| p.op), Some(ParkOp::MainIntoPublic));

    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("w");
    let branch = format!("{QUEUE}/landing-1");
    git(tmp.path(), &["clone", "--quiet", "--branch", &branch, w.origin.to_str().unwrap(), "w"]);
    let _ = Command::new("git").arg("-C").arg(&work).args(["merge", "--quiet", "origin/main"]).output();
    std::fs::write(work.join("README"), "both\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "Merge main"]);
    git(&work, &["push", "--quiet", "origin", &branch]);

    w.pass();
    let st = w.state();
    assert!(st.sets[&1].park.is_none());
    assert!(!crate::graph::blocked(&st, 2));
}

/// A set with main merged into it and work added in the merge, replayed (as
/// a dropped set's work is): the one commit it becomes holds its own work,
/// not main's. Taken as its own, main's change would come back after main
/// reverted it.
#[test]
fn a_squashed_replay_leaves_out_what_merges_brought() {
    let w = World::new();
    let repo = w.trunk.join("squash");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let commit = |file: &str, content: &str| {
        std::fs::write(repo.join(file), content).unwrap();
        git(&repo, &["add", file]);
        git(&repo, &["commit", "--quiet", "-m", file]);
    };
    commit("README", "app\n");
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "--quiet", "-b", "set"]);
    commit("own.txt", "own\n");
    git(&repo, &["checkout", "--quiet", "main"]);
    commit("m.txt", "main's\n");
    git(&repo, &["checkout", "--quiet", "set"]);
    git(&repo, &["merge", "--quiet", "--no-commit", "main"]);
    std::fs::write(repo.join("extra.txt"), "added in the merge\n").unwrap();
    git(&repo, &["add", "extra.txt"]);
    git(&repo, &["commit", "--quiet", "--no-edit"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let picks = crate::git::Git::new(&repo).replayable(&base, &tip, "the set").unwrap();
    assert_eq!(picks.len(), 1);
    let changed = git(&repo, &["diff-tree", "--no-commit-id", "--name-only", "-r", &picks[0]]);
    assert_eq!(changed, "extra.txt\nown.txt");
}

/// A set built on the set below, which was then rewritten and merged into
/// it again. The old copies of the set below's commits aren't grown from
/// its new base, so they aren't taken as this set's own: it is one commit
/// of its own work.
#[test]
fn a_replay_past_a_rewritten_set_below_keeps_none_of_its_old_commits() {
    let w = World::new();
    let repo = w.trunk.join("below");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let commit = |file: &str, content: &str| {
        std::fs::write(repo.join(file), content).unwrap();
        git(&repo, &["add", file]);
        git(&repo, &["commit", "--quiet", "-m", file]);
    };
    commit("README", "app\n");
    git(&repo, &["checkout", "--quiet", "-b", "below"]);
    commit("b.txt", "b\n");
    commit("f.txt", "f\n");
    git(&repo, &["checkout", "--quiet", "-b", "set"]);
    commit("a.txt", "a\n");
    git(&repo, &["checkout", "--quiet", "-b", "rewritten", "main"]);
    commit("b.txt", "b\n");
    commit("f.txt", "f\n");
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "--quiet", "set"]);
    git(&repo, &["merge", "--quiet", "--no-edit", "rewritten"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let picks = crate::git::Git::new(&repo).replayable(&base, &tip, "the set").unwrap();
    assert_eq!(picks.len(), 1);
    let changed = git(&repo, &["diff-tree", "--no-commit-id", "--name-only", "-r", &picks[0]]);
    assert_eq!(changed, "a.txt");
}

/// A fix made in the landing folder while another was pushed, joined by a
/// `git pull` without rebase: both sides of that merge are the set's own,
/// so every commit is kept.
#[test]
fn a_replay_past_a_pull_merge_keeps_both_sides() {
    let w = World::new();
    let repo = w.trunk.join("pull");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let commit = |file: &str, content: &str| {
        std::fs::write(repo.join(file), content).unwrap();
        git(&repo, &["add", file]);
        git(&repo, &["commit", "--quiet", "-m", file]);
    };
    commit("README", "app\n");
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "--quiet", "-b", "pushed"]);
    commit("a.txt", "a\n");
    git(&repo, &["checkout", "--quiet", "-b", "local"]);
    commit("l.txt", "l\n");
    git(&repo, &["checkout", "--quiet", "pushed"]);
    commit("r.txt", "r\n");
    git(&repo, &["checkout", "--quiet", "local"]);
    git(&repo, &["merge", "--quiet", "--no-edit", "pushed"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let picks = crate::git::Git::new(&repo).replayable(&base, &tip, "the set").unwrap();
    let mut subjects: Vec<String> = picks.iter().map(|c| git(&repo, &["log", "-1", "--format=%s", c])).collect();
    subjects.sort();
    assert_eq!(subjects, ["a.txt", "l.txt", "r.txt"]);
}

/// Main merged in cleanly, then a fix pushed by someone else: the merge
/// only brought main in, so a replay leaves it out and keeps the set's own
/// commits, each with who wrote it.
#[test]
fn a_replay_past_a_clean_merge_keeps_the_commits() {
    let w = World::new();
    let repo = w.trunk.join("keep");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let commit = |file: &str, content: &str, author: &str| {
        std::fs::write(repo.join(file), content).unwrap();
        git(&repo, &["add", file]);
        git(&repo, &["commit", "--quiet", "-m", file, &format!("--author={author} <{author}@example.com>")]);
    };
    commit("README", "app\n", "agent");
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "--quiet", "-b", "set"]);
    commit("own.txt", "own\n", "agent");
    git(&repo, &["checkout", "--quiet", "main"]);
    commit("m.txt", "main's\n", "other");
    git(&repo, &["checkout", "--quiet", "set"]);
    git(&repo, &["merge", "--quiet", "--no-edit", "main"]);
    commit("m.txt", "main's, fixed\n", "reviewer");
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let picks = crate::git::Git::new(&repo).replayable(&base, &tip, "the set").unwrap();
    let authors: Vec<String> = picks.iter().map(|c| git(&repo, &["log", "-1", "--format=%an %s", c])).collect();
    assert_eq!(authors, ["agent own.txt", "reviewer m.txt"]);
}

/// A set's branch rewritten on origin by someone else parks the set. The
/// queue's own record of it doesn't depend on origin, so it can be put
/// back as the queue has it. Commits pushed on top are not a rewrite: they
/// are part of the set, and there is nothing to put back over them.
#[test]
fn a_branch_mangled_on_origin_is_put_back_from_the_queues_record() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    let branch = format!("{QUEUE}/landing-1");
    let tip = w.state().sets[&1].tip.clone();
    let push = |file: &str, onto: &str, force: bool| {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("w");
        git(tmp.path(), &["clone", "--quiet", "--branch", onto, w.origin.to_str().unwrap(), "w"]);
        std::fs::write(work.join(file), "x\n").unwrap();
        git(&work, &["add", file]);
        git(&work, &["commit", "--quiet", "-m", file]);
        let mut args = vec!["push", "--quiet", "origin"];
        if force {
            args.push("--force");
        }
        let to = format!("HEAD:{branch}");
        args.push(&to);
        git(&work, &args);
        git(&work, &["rev-parse", "HEAD"])
    };

    push("junk.txt", "main", true);
    w.pass();
    assert_eq!(w.state().sets[&1].park.as_ref().map(|p| p.op), Some(ParkOp::Diverged));
    crate::admin::restore(&w.env(), &w.queue(), 1).unwrap();
    assert!(w.state().sets[&1].park.is_none());
    assert_eq!(git(&w.origin, &["rev-parse", &branch]), tip);

    let fix = push("fix.txt", &branch, false);
    assert!(crate::admin::restore(&w.env(), &w.queue(), 1).is_err());
    assert_eq!(git(&w.origin, &["rev-parse", &branch]), fix);
    assert_eq!(w.state().sets[&1].tip, fix);
}

/// Work forked onto one of two sets that clash inherits the clash. It lands
/// on the set it picked, beside the other: the clash is that pair's to
/// settle, and nothing new is put in parallel.
#[test]
fn a_fork_on_one_of_a_clashing_pair_does_not_go_behind_the_other() {
    let w = World::new();
    let (one, two) = (w.workspace("one"), w.workspace("two"));
    w.commit(&one, "README", "one\n");
    w.land_on_head(&one).unwrap();
    let parked = w.clash_beside(&two, writes("README", "two\n"));
    w.commit(&two, "two.txt", "its own, and more\n");

    w.land_with(&two, Some(vec![]), None).unwrap();

    assert_eq!(w.state().sets[&3].deps, [Dep::Set(parked)]);
}

/// A clash settled the way the new base already has it leaves the replayed
/// commit with nothing of its own. git won't conclude such a pick, and the
/// set stayed parked however it was resolved; the commit is dropped as any
/// other that changes nothing, and the rest of the set goes on.
#[test]
fn a_commit_a_resolution_empties_is_dropped_from_the_replay() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "f.txt", "mine\n");
    w.commit(&ws, "g.txt", "g\n");
    w.land_on_head(&ws).unwrap();

    w.push_onto(1, writes("f.txt", "the fix\n"));
    assert_eq!(w.pass().parked, [2]);
    let mut h = Scripted::default();
    h.content.insert("f.txt".into(), "the fix\n".into());
    w.resolve(&mut h);

    let st = w.state();
    assert!(st.sets[&2].park.is_none(), "{:?}", st.sets[&2].park);
    assert_eq!(w.own_commits(2), 1);
    assert_eq!(w.file_at(&st.sets[&2].tip, "f.txt").as_deref(), Some("the fix\n"));
    assert_eq!(w.file_at(&st.sets[&2].tip, "g.txt").as_deref(), Some("g\n"));
}
