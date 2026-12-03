//! Operations you run on a queue by hand: settle its parked conflicts, drop
//! a set, reconcile it with origin, open a landing's session.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use color_eyre::eyre::{Result, eyre};

use crate::engine::{Handler, Env, PassReport, Work};
use crate::graph;
use crate::queue::Queue;
use crate::state::{Dep, ParkOp, QueueState, SetStatus};
use crate::workspace::{self, Returned};

/// One pass now, in the foreground. With a handler, parked conflicts are
/// retried and handed to it.
///
/// The checks the pass asks for then run with the queue let go (see
/// `pending`), and another pass settles what they vouched for, for as long
/// as there are new ones. The report is of them all.
pub fn sync(env: &Env, q: &Queue, mut handler: Handler<'_>) -> Result<PassReport> {
    let mut report = sync_once(env, q, handler.as_deref_mut(), true)?;
    for _ in 0..crate::pending::ROUNDS {
        let mut notes = Vec::new();
        let ran = crate::pending::run(q, env.agent, None, &mut notes)?;
        for note in notes {
            eprintln!("{}: {note}", q.name);
        }
        if ran == 0 {
            break;
        }
        report = report.then(sync_once(env, q, handler.as_deref_mut(), false)?);
    }
    let st = q.read_state()?;
    report.parked.retain(|n| st.sets.get(n).is_some_and(|s| s.park.is_some()));
    Ok(report)
}

fn sync_once(env: &Env, q: &Queue, handler: Handler<'_>, unpark: bool) -> Result<PassReport> {
    let retry = handler.is_some() && unpark;
    let mut work = Work::begin(q, env.agent, handler, true)?.unwrap();
    if retry {
        // Asked to try again, failed checks get another go too.
        crate::store::Store::open(&q.dir())?.forget_failed_fixes()?;
        work.unpark_conflicts();
        let diverged: Vec<u32> = work
            .st
            .sets
            .iter()
            .filter(|(_, s)| s.park.as_ref().is_some_and(|p| p.op == ParkOp::Diverged))
            .map(|(n, _)| *n)
            .collect();
        for n in diverged {
            work.accept_diverged(n)?;
        }
    }
    let report = work.pass(env.forge);
    // Whatever was settled before a failure stays settled.
    work.save()?;
    report
}

/// Remove a queued set. Its dependents inherit its dependencies and re-sync
/// without it on the pass that follows. Its commits go back to the
/// workspace that landed them, to come back as unlanded on its next sync:
/// otherwise that sync would take them out, as no longer in the queue.
///
/// In a GitHub stack, the PR stacked on it moves down onto what it sat on.
/// GitHub won't change a stacked PR's base, nor link a stack without one of
/// its PRs, closed ones included: so the stack is dissolved first, and the
/// pass links what is left again.
pub fn drop_set(env: &Env, q: &Queue, n: u32) -> Result<Dropped> {
    let mut work = Work::begin(q, env.agent, None, true)?.unwrap();
    // As GitHub has it now: a drop that failed halfway may have unstacked.
    work.observe_stacks(env.forge)?;
    let set = work
        .st
        .sets
        .get(&n)
        .ok_or_else(|| eyre!("no landing-{n} in {}", q.name))?;
    if !matches!(set.status, SetStatus::Queued | SetStatus::Closed) {
        return Err(eyre!("landing-{n} is already {}", set.status));
    }
    // Choros stops watching a dropped set; an open PR would be orphaned.
    if set.status == SetStatus::Queued && set.pr.is_some() {
        return Err(eyre!("landing-{n} has an open PR; close it on GitHub, then drop the set"));
    }
    let branch = set.branch(&q.name);
    let dir = work.git(set.repo()).dir().to_path_buf();
    if let Some(stack) = set.stack {
        env.forge.unstack(&dir, stack)?;
        for s in work.st.sets.values_mut().filter(|s| s.stack == Some(stack)) {
            s.stack = None;
        }
    }
    let set = &work.st.sets[&n];
    let stacked_on: Vec<u32> = work
        .st
        .sets
        .values()
        .filter(|s| s.is_open() && s.pr_base.as_deref() == Some(branch.as_str()))
        .map(|s| s.n)
        .collect();
    let returned = Returned {
        queue: q.name.clone(),
        n,
        base: set.base_sha.clone(),
        tip: set.tip.clone(),
    };
    let source = set.source.clone();
    work.git(&source.repo)
        .run(&["update-ref", &format!("refs/choros/returned/{n}"), &returned.tip])?;
    graph::splice_out(&mut work.st, n);
    let set = work.st.sets.get_mut(&n).unwrap();
    set.status = SetStatus::Dropped;
    set.park = None;
    // Onto main it goes in the pass, once replayed: on main before that, it
    // would count as public and keep the dropped work.
    for m in stacked_on {
        let [p] = graph::sits_on(&work.st, m)[..] else { continue };
        let below = work.st.sets[&p].branch(&q.name);
        let pr = work.st.sets[&m].pr.as_ref().unwrap().number;
        env.forge.set_pr_base(&dir, pr, &below)?;
        work.st.sets.get_mut(&m).unwrap().pr_base = Some(below);
    }
    // The pass deletes the dropped branch once no PR is based on it.
    let report = work.pass(env.forge);
    work.save()?;
    let returned_to = workspace::give_back(&source.workspace, &source.repo, returned)?
        .then(|| source.workspace.join(&source.repo));
    Ok(Dropped {
        report: report?,
        returned_to,
    })
}

pub struct Dropped {
    pub report: PassReport,
    /// The repo its commits went back to, unless that workspace is gone.
    pub returned_to: Option<PathBuf>,
}

/// Put landing-`n`'s branch on origin back to what the queue has for it:
/// the other answer to a branch rewritten there, which `queue resolve`
/// settles by taking origin's; and the answer to one deleted there. The
/// queue's record of a set (its commits, held in the sync clone, and what
/// it sits on) doesn't depend on origin, so the branch can be made again
/// from it.
///
/// Only those two cases: commits added to the branch are part of the set,
/// and GitHub's rebase of a stack is taken as it is, so there origin is
/// not wrong and writing over it would lose work or approvals.
pub fn restore(env: &Env, q: &Queue, n: u32) -> Result<PassReport> {
    let mut work = Work::begin(q, env.agent, None, true)?.unwrap();
    // A set whose PR GitHub closed when its branch went is still one to
    // put back; the PR is reopened by hand after.
    if !work.st.sets.get(&n).is_some_and(|s| matches!(s.status, SetStatus::Queued | SetStatus::Closed)) {
        return Err(eyre!("{} has no landing-{n} to put back", q.name));
    }
    // What origin has now is taken in first, as a pass would: a push on
    // top of the set joins it, and only a rewrite is left to answer.
    work.observe_pushes(&mut PassReport::default())?;
    work.save()?;
    let set = &work.st.sets[&n];
    let (branch, tip) = (set.branch(&q.name), set.tip.clone());
    let git = work.set_git(n);
    if git.rev_parse(&tip)?.is_none() {
        return Err(eyre!("landing-{n}'s tip {tip:.12} is missing from the sync clone; there is nothing to put back"));
    }
    let there = git.rev_parse(&format!("refs/remotes/origin/{branch}"))?;
    let rewritten = set.park.as_ref().filter(|p| matches!(p.op, ParkOp::Diverged | ParkOp::PushedMerge));
    let pushed = q.config.push.private_sets || set.pr.is_some();
    // The lease is on the version the park showed: one pushed since has
    // not been looked at.
    let expect = match (rewritten, &there) {
        (Some(park), _) => Some(park.on.clone()),
        (None, None) if pushed => None,
        (None, None) => return Err(eyre!("landing-{n} is not one the queue pushes, so there is nothing on origin to put back")),
        (None, Some(_)) => {
            return Err(eyre!(
                "origin's {branch} is not rewritten: what was pushed onto it is part of landing-{n}; there is nothing to put back"
            ));
        }
    };
    let rewritten = rewritten.is_some();
    git.push_lease("origin", &tip, &branch, expect.as_deref())?;
    let set = work.st.sets.get_mut(&n).unwrap();
    set.remote = Some(tip);
    if rewritten {
        set.park = None;
    }
    work.save()?;
    let report = work.pass(env.forge)?;
    work.save()?;
    Ok(report)
}

/// Differences between the queue's state and origin that a pass would not fix on
/// its own, then a pass.
pub fn doctor(env: &Env, q: &Queue) -> Result<Vec<String>> {
    let mut work = Work::begin(q, env.agent, None, true)?.unwrap();
    let mut notes = Vec::new();
    for (n, set) in &work.st.sets {
        if !set.is_open() {
            continue;
        }
        let branch = set.branch(&q.name);
        let git = work.set_git(*n);
        let remote = git.rev_parse(&format!("refs/remotes/origin/{branch}"))?;
        match (&set.remote, &remote) {
            (Some(_), None) => notes.push(format!("landing-{n}: gone from origin; it will be pushed again")),
            (None, Some(r)) => notes.push(format!(
                "landing-{n}: origin has {branch} at {r:.12} but Choros never pushed it; leaving it alone"
            )),
            (Some(a), Some(b)) if a != b => notes.push(format!(
                "landing-{n}: origin moved from {a:.12} to {b:.12}"
            )),
            _ => {}
        }
        if git.rev_parse(&set.tip)?.is_none() {
            notes.push(format!("landing-{n}: its tip {:.12} is missing from the sync clone", set.tip));
        }
    }
    let report = work.pass(env.forge)?;
    work.save()?;
    if !report.parked.is_empty() {
        notes.push("conflicts are parked; run `choros queue resolve`".into());
    }
    Ok(notes)
}

/// The landing folder and the forked session to resume there.
pub fn landing_session(q: &Queue, n: u32, session: Option<&str>) -> Result<(PathBuf, Option<String>)> {
    let st = q.read_state()?;
    let set = st
        .sets
        .get(&n)
        .ok_or_else(|| eyre!("no landing-{n} in {}", q.name))?;
    let dir = [q.landing_dir(n), q.archived_landing_dir(n)]
        .into_iter()
        .find(|d| d.exists())
        .ok_or_else(|| eyre!("landing-{n} of {} has no folder", q.name))?;
    let fork = match session {
        Some(s) => Some(
            set.sessions
                .iter()
                .find(|f| f.fork == s || f.source == s)
                .map(|f| f.fork.clone())
                .ok_or_else(|| eyre!("landing-{n} has no session {s}"))?,
        ),
        None => set.sessions.first().map(|f| f.fork.clone()),
    };
    Ok((dir, fork))
}

/// Replace a private set's dependencies. A set with a PR had its place
/// settled before the PR opened, so it must be unpublished to change them:
/// its PR is closed, and a new one opens when it may again. Not while
/// another set's PR is built on it.
pub fn set_deps(env: &Env, q: &Queue, n: u32, deps: Vec<Dep>, unpublish: bool) -> Result<PassReport> {
    let mut deps: Vec<Dep> = deps
        .into_iter()
        .map(|d| match d {
            Dep::Cross { queue, n } if queue == q.name => Dep::Set(n),
            d => d,
        })
        .collect();
    deps.sort();
    deps.dedup();
    let mut work = Work::begin(q, env.agent, None, true)?.unwrap();
    let set = work
        .st
        .sets
        .get(&n)
        .ok_or_else(|| eyre!("no landing-{n} in {}", q.name))?;
    if !set.is_open() {
        return Err(eyre!("landing-{n} is {}; its dependencies are fixed", set.status));
    }
    if set.pr.is_some() {
        if !unpublish {
            return Err(eyre!("landing-{n} has a PR; to change its dependencies, unpublish it (`choros landing deps {n} … --unpublish` closes the PR)"));
        }
        // A closed PR still counts: reopened, it is built on this set again.
        let public_after: Vec<String> = work
            .st
            .sets
            .values()
            .filter(|s| matches!(s.status, SetStatus::Queued | SetStatus::Closed) && s.pr.is_some() && s.deps.contains(&Dep::Set(n)))
            .map(|s| format!("landing-{}", s.n))
            .collect();
        if !public_after.is_empty() {
            return Err(eyre!("{} has a PR and waits on landing-{n}; unpublish it first", public_after.join(", ")));
        }
        let open_deps: Vec<Dep> = work.st.sets[&n]
            .deps
            .iter()
            .filter(|d| match d {
                Dep::Set(m) => work.st.sets.get(m).is_some_and(|s| s.is_open()),
                Dep::Cross { .. } => true,
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut open_deps = open_deps;
        open_deps.sort();
        if open_deps == deps {
            return Err(eyre!("landing-{n} already waits on just that; unpublishing would only close its PR and open another"));
        }
    }
    for d in &deps {
        match d {
            Dep::Set(m) if *m == n => return Err(eyre!("landing-{n} cannot depend on itself")),
            Dep::Set(m) => {
                if !work.st.sets.get(m).is_some_and(|s| s.is_open()) {
                    return Err(eyre!("landing-{m} is not queued"));
                }
            }
            Dep::Cross { queue, n: m } => {
                let other = Queue::open(&q.trunk, queue)?;
                if !other.read_state()?.sets.get(m).is_some_and(|s| s.is_open()) {
                    return Err(eyre!("{queue}/landing-{m} is not queued"));
                }
            }
        }
    }
    let previous = std::mem::replace(&mut work.st.sets.get_mut(&n).unwrap().deps, deps);
    if graph::has_cycle(&work.st) || waits_on_itself_across_queues(q, &work.st, n)? {
        work.st.sets.get_mut(&n).unwrap().deps = previous;
        return Err(eyre!("that would make a dependency cycle"));
    }
    if let Some(pr) = work.st.sets[&n].pr.clone() {
        // As GitHub has it now, as drop_set does: a PR in a stack can't close alone.
        work.observe_stacks(env.forge)?;
        let dir = work.git(work.st.sets[&n].repo()).dir().to_path_buf();
        if let Some(stack) = work.st.sets[&n].stack {
            env.forge.unstack(&dir, stack)?;
            for s in work.st.sets.values_mut().filter(|s| s.stack == Some(stack)) {
                s.stack = None;
            }
        }
        env.forge.close_pr(&dir, pr.number, "Unpublished by choros to change what it waits on; it comes back as a new PR that names this one.")?;
        let set = work.st.sets.get_mut(&n).unwrap();
        set.pr = None;
        set.review = None;
        set.pr_base = None;
        set.replaces.push(pr.number);
        // Saved before the pass, which may run for minutes: state left
        // naming the closed PR would mark the set closed and hold up its line.
        work.save()?;
    }
    let report = work.pass(env.forge);
    work.save()?;
    report
}

/// Whether landing-`n` of `q` ends up waiting on itself through other
/// queues' sets. `graph::has_cycle` sees one queue only, and a loop through
/// another would leave every set in it waiting for good, with no error.
fn waits_on_itself_across_queues(q: &Queue, st: &QueueState, n: u32) -> Result<bool> {
    let mut states: BTreeMap<String, QueueState> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut stack: Vec<(String, u32)> = vec![(q.name.clone(), n)];
    while let Some((queue, m)) = stack.pop() {
        if !seen.insert((queue.clone(), m)) {
            continue;
        }
        if queue != q.name && !states.contains_key(&queue) {
            states.insert(queue.clone(), Queue::open(&q.trunk, &queue)?.read_state()?);
        }
        let state = if queue == q.name { st } else { &states[&queue] };
        let Some(set) = state.sets.get(&m).filter(|s| s.is_open()) else {
            continue;
        };
        for d in &set.deps {
            let next = match d {
                Dep::Set(k) => (queue.clone(), *k),
                Dep::Cross { queue, n: k } => (queue.clone(), *k),
            };
            if next == (q.name.clone(), n) {
                return Ok(true);
            }
            stack.push(next);
        }
    }
    Ok(false)
}
