//! Everything that changes a queue happens here, under its lock, in its sync
//! clone. The daemon's pass is level-triggered: it works out what every set
//! *should* look like from the graph, origin and GitHub, and fixes whatever
//! differs — so a crash halfway simply heals on the next pass.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, eyre};

use crate::agent::{Agent, AgentSlot};
use crate::forge::{Forge, PrRequest, PrState, RepoSettings};
use crate::git::{Git, InProgress, Step};
use crate::pending::{Job, Redo, Task, by_agent, by_rules};
use crate::graph;
use crate::mend::{self, By, Mended, Sides};
use crate::queue::{Queue, QueueLock};
use crate::state::{
    AgentSession, BaseSpec, ChangeBy, LandingSet, Composition, Dep, MergeHead, Park, ParkOp, PendingPush, QueueState, RepoState,
    Resolution, SetStatus, branch, now_secs,
};
use crate::store::Store;

/// How long after a merge GitHub is left to rebase the stack above it
/// before Choros replays what it left alone. A long stack takes GitHub
/// longer; its pushes are taken whenever they come.
pub const RESTACK_GRACE_SECS: u64 = 300;

pub struct Env<'a> {
    pub forge: &'a dyn Forge,
    pub agent: &'a dyn Agent,
    /// Where `~/.claude` lives, for finding sessions to fork.
    pub home: Option<PathBuf>,
}

/// Decides what happens when an operation conflicts. The daemon has none, so
/// conflicts park; `choros queue resolve` and an interactive land supply one.
pub trait ConflictHandler {
    /// A conflict is in progress in `conflict.dir`. Leave it resolved and
    /// staged and say so, or decline (the operation is then parked).
    fn resolve(&mut self, conflict: &Conflict) -> Result<Handled>;
    /// Whether to try parked operations again though nothing under them
    /// changed. Someone asking at a terminal, yes; the daemon, which had
    /// its try when the conflict came up, no.
    fn retries_parked(&self) -> bool {
        true
    }
}

/// Handlers own what they need; the bound keeps reborrowing one simple.
pub type Handler<'h> = Option<&'h mut (dyn ConflictHandler + 'static)>;

pub struct Conflict<'a> {
    pub queue: &'a str,
    pub repo: &'a str,
    /// What it brings together (see `Git::conflict_key`), the same every
    /// time it is met.
    pub key: &'a str,
    pub dir: &'a Path,
    pub operation: String,
    pub files: Vec<String>,
    /// Earlier resolutions touching the same files, as remerge diffs.
    pub recorded: Vec<String>,
    /// The sets whose changes meet in `files`, and what each is for.
    pub sides: Vec<crate::context::Side>,
    pub slot: &'a AgentSlot,
    pub agent: &'a dyn Agent,
    pub settings: &'a crate::state::ResolverConfig,
}

impl Conflict<'_> {
    pub fn brief(&self) -> crate::agent::ConflictBrief<'_> {
        crate::agent::ConflictBrief {
            dir: self.dir,
            operation: &self.operation,
            files: &self.files,
            recorded: &self.recorded,
            sides: &self.sides,
            session: self.slot,
            model: &self.settings.model,
            timeout: std::time::Duration::from_secs(u64::from(self.settings.timeout_minutes) * 60),
            user_claude_md: self.settings.user_claude_md,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handled {
    /// `session`: the resync agent's session that was started or resumed
    /// (by the agent, or by you driving it), so it now exists to resume.
    /// `by`: whose fix it is, [`By::Agent`] or [`By::Hand`].
    Resolved { session: Option<AgentSlot>, by: By },
    /// It had its go and left the conflict as it was.
    Declined,
    /// It didn't look at it this time; the park waits for a later go.
    Deferred,
    /// It will, once the queue is let go: the agent is queued to run then
    /// (see `pending`), and the park waits on it.
    Later,
}

/// What one pass did, for the daemon's log and for tests.
#[derive(Debug, Default)]
pub struct PassReport {
    pub merged: Vec<u32>,
    pub closed: Vec<u32>,
    pub resynced: Vec<u32>,
    pub updated_public: Vec<u32>,
    pub opened: Vec<u32>,
    /// Opened as stacked PRs, behind the front.
    pub stacked: Vec<u32>,
    /// Stacked sets whose branch GitHub rebased after a merge, taken as is.
    pub adopted: Vec<u32>,
    /// Stacked sets left empty by a replay, folded into the set below.
    pub folded: Vec<u32>,
    /// Linked stacked sets the set below newly moved under, left for
    /// GitHub's Rebase stack: a push of Choros's would cost their approvals.
    pub behind_in_stack: Vec<u32>,
    /// Merged without a PR: every change in them was already on main.
    pub already_on_main: Vec<u32>,
    pub parked: Vec<u32>,
    /// Pushes origin refused; the old tip was kept and the next pass retries.
    pub push_failed: Vec<u32>,
    /// The diffbase is parked, so nothing else moved.
    pub diffbase_parked: bool,
    /// Other trouble the pass worked around, to be retried next pass.
    pub errors: Vec<String>,
}

impl PassReport {
    /// This pass and a `later` one as one: what either did or met. A set
    /// parked by one and settled by the other is for the caller to sort
    /// out, from the queue as it now stands.
    pub fn then(mut self, later: PassReport) -> PassReport {
        for (did, more) in [
            (&mut self.parked, later.parked),
            (&mut self.push_failed, later.push_failed),
            (&mut self.merged, later.merged),
            (&mut self.closed, later.closed),
            (&mut self.resynced, later.resynced),
            (&mut self.updated_public, later.updated_public),
            (&mut self.opened, later.opened),
            (&mut self.stacked, later.stacked),
            (&mut self.adopted, later.adopted),
            (&mut self.folded, later.folded),
            (&mut self.already_on_main, later.already_on_main),
        ] {
            for n in more {
                if !did.contains(&n) {
                    did.push(n);
                }
            }
        }
        self.behind_in_stack = later.behind_in_stack;
        self.diffbase_parked = later.diffbase_parked;
        self.errors.extend(later.errors);
        self
    }
}

/// One locked session of work on a queue. Git work happens in the sync clone
/// of whichever repo the set or merge head at hand is in.
pub struct Work<'q, 'h> {
    pub q: &'q Queue,
    pub st: QueueState,
    pub agent: &'q dyn Agent,
    pub handler: Handler<'h>,
    /// Whether the handler had a go at the conflict the last build or
    /// replay stopped on: what a park made from it records.
    conflict_tried: bool,
    /// Stacked sets the last replay left with nothing of their own; see
    /// `fold_into_below`.
    emptied: BTreeSet<u32>,
    /// Commits this session already holds a ref to; see `keep`.
    kept: RefCell<BTreeSet<String>>,
    /// Slow work asked for since the last save, to join the queue's
    /// pending jobs when it saves; see `pending`.
    queued: RefCell<Vec<Job>>,
    /// Whether the conflict the last build or replay stopped on waits on
    /// such a job: what a park made from it records.
    pub(crate) awaiting: bool,
    _lock: QueueLock,
}

impl<'q, 'h> Work<'q, 'h> {
    /// Fetch, lock, recover the sync clones. `None` when `wait` is false and
    /// someone else holds the queue.
    pub fn begin(
        q: &'q Queue,
        agent: &'q dyn Agent,
        handler: Handler<'h>,
        wait: bool,
    ) -> Result<Option<Self>> {
        Self::prefetch(q)?;
        let lock = if wait {
            q.lock()?
        } else {
            match q.try_lock()? {
                Some(l) => l,
                None => return Ok(None),
            }
        };
        Self::locked(q, agent, handler, lock).map(Some)
    }

    /// Fetch each repo with the queue's lock let go, for `locked` to take.
    /// Whoever takes the lock themselves must call this before.
    pub fn prefetch(q: &Queue) -> Result<()> {
        for repo in q.read_state()?.repos.keys() {
            q.prefetch(repo)?;
        }
        Ok(())
    }

    /// As `begin`, with the queue's lock already held.
    pub fn locked(q: &'q Queue, agent: &'q dyn Agent, handler: Handler<'h>, lock: QueueLock) -> Result<Self> {
        let st = q.read_state()?;
        for repo in st.repos.keys() {
            q.recover(repo)?;
            let pending = st.sets.values().any(|s| s.pending.is_some() && s.repo() == repo);
            q.take_fetched(repo, pending)?;
        }
        let mut work = Work {
            q,
            st,
            agent,
            handler,
            conflict_tried: false,
            emptied: BTreeSet::new(),
            kept: RefCell::default(),
            queued: RefCell::default(),
            awaiting: false,
            _lock: lock,
        };
        work.settle_pending_pushes()?;
        for set in work.st.sets.values_mut().filter(|s| s.is_open() && s.change.is_none()) {
            set.changed(ChangeBy::Found, Vec::new());
        }
        Ok(work)
    }

    /// A push journalled but never confirmed: keep its tip if origin has it,
    /// otherwise put the old one back.
    fn settle_pending_pushes(&mut self) -> Result<()> {
        let name = self.q.name.clone();
        let ids: Vec<u32> = self.st.sets.keys().copied().collect();
        for n in ids {
            let Some(pending) = self.st.sets[&n].pending.clone() else { continue };
            let remote = self
                .set_git(n)
                .rev_parse(&format!("refs/remotes/origin/{}", branch(&name, n)))?;
            let set = self.st.sets.get_mut(&n).unwrap();
            if remote.as_deref() == Some(set.tip.as_str()) {
                set.remote = remote;
            } else {
                set.tip = pending.old_tip;
                set.base = pending.old_base;
                set.base_sha = pending.old_base_sha;
            }
            set.pending = None;
        }
        Ok(())
    }

    /// The jobs asked for since the last save, before they reach the
    /// queue's record: for a land, which runs them itself and tries again.
    pub fn take_queued(&self) -> Vec<Job> {
        self.queued.take()
    }

    pub fn has_queued(&self) -> bool {
        !self.queued.borrow().is_empty()
    }

    pub fn save(&mut self) -> Result<()> {
        self.keep();
        for job in self.queued.take() {
            if !self.st.pending.contains(&job) {
                self.st.pending.push(job);
            }
        }
        self.q.write_state(&self.st)
    }

    /// Hold a ref to every open set's change and to where it now sits. A
    /// replay leaves the commits it replaces on no branch, and git would
    /// in time delete what the queue's record of the set still names.
    /// Never an error: the record must not hold up the queue.
    fn keep(&self) {
        let mut kept = self.kept.borrow_mut();
        let mut by_repo: BTreeMap<&str, Vec<(u32, &str)>> = BTreeMap::new();
        for set in self.st.sets.values().filter(|s| s.is_open()) {
            for sha in [Some(set.tip.as_str()), set.change.as_ref().map(|c| c.tip.as_str())].into_iter().flatten() {
                let held = by_repo.entry(set.repo()).or_default();
                if !kept.contains(sha) && !held.contains(&(set.n, sha)) {
                    held.push((set.n, sha));
                }
            }
        }
        for (repo, shas) in by_repo {
            let refs: Vec<(String, &str)> = shas.iter().map(|(n, sha)| (format!("refs/choros/kept/{n}/{sha}"), *sha)).collect();
            let git = self.git(repo);
            // One commit git no longer has refuses the lot; the rest are
            // still worth holding.
            if git.update_refs(&refs).is_err() {
                for one in &refs {
                    let _ = git.update_refs(std::slice::from_ref(one));
                }
            }
            kept.extend(shas.iter().map(|(_, sha)| sha.to_string()));
        }
    }

    /// The sync clone of `repo`.
    pub fn git(&self, repo: &str) -> Git {
        self.q.git(repo)
    }

    /// The sync clone of set `n`'s repo.
    pub fn set_git(&self, n: u32) -> Git {
        self.git(self.st.sets[&n].repo())
    }

    /// Ready the queue to take `repo`; see [`Queue::ensure_repo`].
    pub fn ensure_repo(&mut self, repo: &str) -> Result<()> {
        if !self.st.repos.contains_key(repo) {
            self.q.ensure_repo(&mut self.st, repo)?;
            self.q.fetch(repo)?;
            self.save()?;
        }
        Ok(())
    }

    fn repo_state(&self, repo: &str) -> Result<&RepoState> {
        self.st
            .repos
            .get(repo)
            .ok_or_else(|| eyre!("queue {} has nothing in {repo}", self.q.name))
    }

    /// The branch `repo`'s work lands on.
    pub fn main_branch(&self, repo: &str) -> Result<String> {
        Ok(self.repo_state(repo)?.main.clone())
    }

    pub fn main_sha(&self, repo: &str) -> Result<String> {
        self.git(repo)
            .sha(&format!("refs/remotes/origin/{}", self.main_branch(repo)?))
    }

    /// Bring a conflicting step in `repo`'s sync clone to a conclusion:
    /// resolved and committed (`None`), or aborted (`Some(files)`) for the
    /// caller to park. A conflict that can be settled whole without
    /// judgment is; any other goes to the handler as git left it.
    fn settle(&mut self, repo: &str, step: Step, operation: &str) -> Result<Option<Vec<String>>> {
        let Step::Conflict(files) = step else {
            return Ok(None);
        };
        let git = self.git(repo);
        self.conflict_tried = false;
        self.awaiting = false;
        let sides = git.conflict_sides()?;
        let conflict = git.conflict_key()?;
        // The agent's fix of this very conflict, made and checked with the
        // queue let go, is taken whole: it is the tree the check passed on.
        if let Some(check) = crate::repos::read(&self.q.trunk, repo)?.check
            && let Some((tree, Ok(()))) = self.kept_fix(repo, &conflict, &by_agent(&check))?
        {
            git.run(&["read-tree", "--reset", "-u", &tree])?;
            let mut mended = Vec::new();
            for s in &sides {
                let result = git.rev_parse_any(&format!(":0:{}", s.path))?;
                mended.push(Mended { path: s.path.clone(), result, by: By::Agent, remembered: false });
            }
            return self.conclude(repo, &sides, mended).map(|()| None);
        }
        let before = self.queued.borrow().len();
        if let Some(mended) = self.mend(repo, &sides, &conflict)? {
            return self.conclude(repo, &sides, mended).map(|()| None);
        }
        // A fix made without judgment waits for its check, not for the agent.
        if self.queued.borrow().len() > before {
            for job in &mut self.queued.borrow_mut()[before..] {
                job.what = operation.to_string();
            }
            self.awaiting = true;
            git.abort_in_progress()?;
            return Ok(Some(files));
        }
        let Some(handler) = self.handler.as_deref_mut() else {
            git.abort_in_progress()?;
            return Ok(Some(files));
        };
        let rs = self.st.repos.get(repo).ok_or_else(|| eyre!("queue {} has nothing in {repo}", self.q.name))?;
        let slot = agent_slot(rs, self.q.config.agent.resolver.rotate_after);
        let recorded = recorded_for(&git, rs, &files);
        let context = crate::context::sides(self.q, &self.st, repo, &files);
        let handled = handler.resolve(&Conflict {
            queue: &self.q.name,
            repo,
            key: &conflict,
            dir: git.dir(),
            operation: operation.to_string(),
            files: files.clone(),
            recorded,
            sides: context,
            slot: &slot,
            agent: self.agent,
            settings: &self.q.config.agent.resolver,
        })?;
        if let Handled::Resolved { session, by } = &handled {
            if let Some(session) = session {
                record_session(self.st.repos.get_mut(repo).unwrap(), session);
            }
            if let Some(problem) = git.resolution_problems()? {
                git.abort_in_progress()?;
                return Err(eyre!("the resolution was not accepted: {problem}"));
            }
            let mut mended = Vec::new();
            for s in &sides {
                mended.push(Mended {
                    path: s.path.clone(),
                    result: git.rev_parse_any(&format!(":0:{}", s.path))?,
                    by: by.clone(),
                    remembered: false,
                });
            }
            return self.conclude(repo, &sides, mended).map(|()| None);
        }
        if handled == Handled::Later {
            let step = match git.in_progress()? {
                Some(InProgress::Merge) => Redo::Merge,
                _ => Redo::CherryPick,
            };
            let other = ["MERGE_HEAD", "CHERRY_PICK_HEAD"]
                .iter()
                .find_map(|r| git.rev_parse(r).ok().flatten())
                .unwrap_or_default();
            self.queued.borrow_mut().push(Job {
                repo: repo.to_string(),
                what: operation.to_string(),
                task: Task::Agent { conflict: conflict.clone(), step, head: git.head()?, other },
            });
            self.awaiting = true;
        }
        self.conflict_tried = handled == Handled::Declined;
        git.abort_in_progress()?;
        Ok(Some(files))
    }

    /// Settle the conflict in progress if every file in it can be settled
    /// without judgment (see [`crate::mend`]) and the result can be
    /// trusted, leaving it staged. Otherwise `None`, with the conflict as
    /// git left it.
    ///
    /// An answer that follows from the file's three versions alone, and
    /// that this queue has trusted before, is trusted again. Anything else
    /// must pass the repo's check here: a new answer, and one that took
    /// judgment or the rest of the tree, which was right for another tree.
    fn mend(&self, repo: &str, sides: &[Sides], conflict: &str) -> Result<Option<Vec<Mended>>> {
        let git = self.git(repo);
        let store = Store::open(&self.q.dir())?;
        let config = &self.q.config.merge;
        let command = |s: &Sides| config.rule_for(&s.path).and_then(|r| r.regenerate.as_ref());
        // Nothing left conflicted, yet not accepted as resolved: not ours
        // to pass.
        if sides.is_empty() {
            return Ok(None);
        }
        let mut mended = Vec::new();
        for s in sides.iter().filter(|s| command(s).is_none()) {
            match mend::mend(&git, config, &store, repo, s)? {
                Some(m) => mended.push(m),
                None => return Ok(None),
            }
        }
        let made_again: Vec<(&Sides, &String)> = sides.iter().filter_map(|s| Some((s, command(s)?))).collect();
        // Putting a conflict back, should the check fail once the commands
        // have run, takes a regular file both sides have.
        if !made_again.is_empty() && sides.iter().any(|s| s.ours.is_none() || s.theirs.is_none() || !s.regular()) {
            return Ok(None);
        }
        let trusted = mended.iter().all(|m| m.remembered && m.by.from_the_file_alone()) && made_again.is_empty();
        let check = crate::repos::read(&self.q.trunk, repo)?.check;
        if !trusted && check.is_none() {
            return Ok(None);
        }
        let mode = |path: &str| sides.iter().find(|s| s.path == path).map_or("100644", Sides::mode);
        let failed = |paths: &[&str]| {
            let check = check.as_deref().unwrap_or_default();
            eprintln!("{}: `{check}` failed on {} as settled without judgment", self.q.name, paths.join(", "));
        };
        // What the rules made of this very conflict before, and how its
        // check went, once it has run (with the queue let go).
        let by = check.as_deref().map(|c| by_rules(config, c));
        let before = match &by {
            Some(by) if !trusted => self.kept_fix(repo, conflict, by)?,
            _ => None,
        };
        if made_again.is_empty() {
            if !trusted {
                let settled: Vec<(&str, &str, Option<&str>)> =
                    mended.iter().map(|m| (m.path.as_str(), mode(&m.path), m.result.as_deref())).collect();
                let tree = git.tree_settled(&settled)?;
                match before {
                    Some((kept, Ok(()))) => take_tree(&git, &kept, &mut mended)?,
                    // Another answer (the queue's remembered ones changed)
                    // gets a check of its own.
                    Some((kept, Err(()))) if kept == tree => {
                        failed(&mended.iter().map(|m| m.path.as_str()).collect::<Vec<_>>());
                        return Ok(None);
                    }
                    _ => {
                        self.queue_check(repo, conflict, by.unwrap(), &tree, check.as_deref().unwrap())?;
                        return Ok(None);
                    }
                }
            }
            for m in &mended {
                git.stage_blob(&m.path, mode(&m.path), m.result.as_deref())?;
            }
            return Ok(Some(mended));
        }
        // Commands can take minutes and need not make the same bytes twice:
        // a conflict met before is taken as it went then, without them.
        match before {
            Some((kept, Ok(()))) => {
                for (s, command) in &made_again {
                    let by = By::Regenerate((*command).clone());
                    mended.push(Mended { path: s.path.clone(), result: None, by, remembered: true });
                }
                take_tree(&git, &kept, &mut mended)?;
                for m in &mended {
                    git.stage_blob(&m.path, mode(&m.path), m.result.as_deref())?;
                }
                return Ok(Some(mended));
            }
            Some((_, Err(()))) => {
                failed(&sides.iter().map(|s| s.path.as_str()).collect::<Vec<_>>());
                return Ok(None);
            }
            None => {}
        }
        // A command needs the tree as it will be, so everything else is
        // staged first; all is put back once the check is queued.
        for m in &mended {
            git.stage_blob(&m.path, mode(&m.path), m.result.as_deref())?;
        }
        let made: Result<Vec<Mended>> = made_again.iter().map(|(s, command)| mend::regenerate(&git, &s.path, command)).collect();
        // Whatever else the commands touched is not part of the fix.
        git.discard_unstaged()?;
        let queued = made.and_then(|_| {
            let tree = git.run(&["write-tree"])?;
            self.queue_check(repo, conflict, by.unwrap(), &tree, check.as_deref().unwrap())
        });
        if let Err(e) = queued {
            eprintln!("{}: {e:#}", self.q.name);
        }
        git.unresolve(&sides.iter().map(|s| s.path.clone()).collect::<Vec<_>>())?;
        Ok(None)
    }

    /// What `conflict` came to before, settled by `by`, and whether its
    /// check passed: a tree git has since cleaned up is no answer.
    fn kept_fix(&self, repo: &str, conflict: &str, by: &str) -> Result<Option<(String, std::result::Result<(), ()>)>> {
        let kept = Store::open(&self.q.dir())?.fix(repo, conflict, by)?;
        Ok(kept
            .filter(|(tree, _)| self.git(repo).has_object(tree))
            .map(|(tree, verdict)| (tree, verdict.map_err(|_| ()))))
    }

    /// Queue `check` on `tree`, `conflict` settled by the merge rules, to
    /// run with the queue let go (see `pending`).
    fn queue_check(&self, repo: &str, conflict: &str, by: String, tree: &str, check: &str) -> Result<()> {
        // The check needs a commit to stand on.
        let fix = self
            .git(repo)
            .run(&["commit-tree", tree, "-p", "HEAD", "-m", "choros: a fix made without judgment, for the check"])?;
        self.queued.borrow_mut().push(Job {
            repo: repo.to_string(),
            what: String::new(),
            task: Task::Check {
                conflict: conflict.to_string(),
                by,
                tree: tree.to_string(),
                commit: fix,
                check: check.to_string(),
            },
        });
        Ok(())
    }

    /// Finish the step whose conflict is settled, and record what settled
    /// each file.
    fn conclude(&mut self, repo: &str, sides: &[Sides], mended: Vec<Mended>) -> Result<()> {
        let git = self.git(repo);
        git.conclude()?;
        let files: Vec<String> = mended.iter().map(|m| m.path.clone()).collect();
        self.record_resolution(repo, &files)?;
        let settled: Vec<(&Sides, &Mended)> =
            mended.iter().filter_map(|m| Some((sides.iter().find(|s| s.path == m.path)?, m))).collect();
        Store::open(&self.q.dir())?.settle(repo, &git.head()?, &settled)
    }

    fn record_resolution(&mut self, repo: &str, files: &[String]) -> Result<()> {
        let git = self.git(repo);
        let commit = git.head()?;
        let files = if files.is_empty() {
            git.changed_files(&commit).unwrap_or_default()
        } else {
            files.to_vec()
        };
        if let Some(rs) = self.st.repos.get_mut(repo) {
            rs.resolutions.push(Resolution { commit, files });
        }
        Ok(())
    }

    /// Start at `main` and merge in each tip. Tips already contained are
    /// skipped and a tip containing everything so far is fast-forwarded to,
    /// so the same inputs always give the same commit when no merge is needed.
    /// On a conflict that was not resolved: the index of the tip that clashed,
    /// and the files.
    pub fn build(
        &mut self,
        repo: &str,
        main: &str,
        tips: &[String],
        what: &str,
    ) -> Result<std::result::Result<String, (usize, Vec<String>)>> {
        let git = self.git(repo);
        git.checkout_detached(main)?;
        for (i, tip) in tips.iter().enumerate() {
            let head = git.head()?;
            if git.is_ancestor(tip, &head)? {
                continue;
            }
            if git.is_ancestor(&head, tip)? {
                git.checkout_detached(tip)?;
                continue;
            }
            let step = git.merge(tip, &format!("Merge {tip:.12} into {what}"))?;
            if let Some(files) = self.settle(repo, step, &format!("building {what}"))? {
                return Ok(Err((i, files)));
            }
        }
        Ok(Ok(git.head()?))
    }

    /// Cherry-pick `commits` onto `base`, one at a time, dropping any that
    /// change nothing there: their change already reached the base, and a
    /// PR listing them would carry their messages for nothing.
    pub fn replay(
        &mut self,
        repo: &str,
        base: &str,
        commits: &[String],
        what: &str,
    ) -> Result<std::result::Result<String, Vec<String>>> {
        let git = self.git(repo);
        git.checkout_detached(base)?;
        for c in commits {
            let step = git.cherry_pick(c)?;
            if let Some(files) = self.settle(repo, step, &format!("replaying {what} onto its new base"))? {
                return Ok(Err(files));
            }
            if git.is_empty_commit("HEAD")? {
                git.reset_hard("HEAD^")?;
            }
        }
        Ok(Ok(git.head()?))
    }

    /// The base set `n` should sit on now.
    pub fn desired_base(&self, n: u32) -> Result<BaseSpec> {
        let set = &self.st.sets[&n];
        let repo = set.repo();
        let git = self.git(repo);
        let unmerged = graph::unmerged_deps(&self.st, n);
        let tips = graph::leaves(&self.st, &unmerged)
            .into_iter()
            .map(|d| (d, self.st.sets[&d].tip.clone()))
            .collect();
        // Keep the main we already built on unless it lacks a dependency that
        // merged since; following main for its own sake would rewrite every
        // private set on every merge to main. With a diffbase there is nothing
        // to keep: the diffbase only moves when it has to.
        let merged_points: Vec<String> = graph::merged_deps(&self.st, n)
            .into_iter()
            .filter_map(|d| self.st.sets[&d].merged_into.clone())
            .collect();
        let main = match &set.base.main {
            Some(m)
                if self.repo_state(repo)?.diffbase.is_none()
                    && git.is_ancestor(m, &self.main_sha(repo)?)?
                    && merged_points.iter().all(|p| git.is_ancestor(p, m).unwrap_or(false)) =>
            {
                m.clone()
            }
            _ => self.root(repo)?,
        };
        let main = self.stackable_main(n, main)?;
        Ok(BaseSpec {
            main: Some(main),
            deps: tips,
        })
    }

    /// A set that may stack on a set with a PR must build on no main that
    /// set lacks: its PR's diff, against that set's branch, would show the
    /// difference. So it takes the newest main the set below has, unless
    /// its commits conflict there; then it stays private, as without stacks.
    fn stackable_main(&self, n: u32, main: String) -> Result<String> {
        let set = &self.st.sets[&n];
        if !self.q.config.stack.enabled || self.repo_state(set.repo())?.diffbase.is_some() {
            return Ok(main);
        }
        let Some(p) = self.stack_spot(n) else { return Ok(main) };
        let under = &self.st.sets[&p];
        let git = self.git(set.repo());
        if git.is_ancestor(&main, &under.tip)?
            || git.replay_tree(&set.base_sha, &set.tip, &under.tip)?.is_none()
        {
            return Ok(main);
        }
        let below = git.run(&["merge-base", &under.tip, &self.main_sha(set.repo())?])?;
        // Not without a dependency that merged since: it lives in main alone.
        for d in graph::merged_deps(&self.st, n) {
            if let Some(at) = &self.st.sets[&d].merged_into
                && !git.is_ancestor(at, &below)?
            {
                return Ok(main);
            }
        }
        Ok(below)
    }

    /// The commits a replay of `n` starts from, as `from..through`. As it
    /// now sits, by default: what was settled to put it there carries
    /// forward while what it sits on only moves on. Once a set it sat on
    /// is no longer under it (dropped, or put after it), that settling was
    /// made against work that is gone, so the replay starts again from the
    /// set's change as it was left.
    fn to_replay(&self, n: u32) -> (String, String) {
        let set = &self.st.sets[&n];
        let under = graph::ancestors(&self.st, n);
        let lost = set.base.deps.iter().any(|(d, _)| !under.contains(d));
        match &set.change {
            Some(c) if lost && self.set_git(n).has_object(&c.tip) => (c.base.clone(), c.tip.clone()),
            _ => (set.base_sha.clone(), set.tip.clone()),
        }
    }

    /// Rebuild `n`'s base from `spec` and replay its own commits onto it.
    pub fn resync(&mut self, n: u32, spec: BaseSpec) -> Result<bool> {
        let set = self.st.sets[&n].clone();
        let repo = set.repo();
        let title = self.q.pr_title(&set).unwrap_or_else(|_| set.branch(&self.q.name));
        let (from, through) = self.to_replay(n);
        let own = self.git(repo).replayable(&from, &through, &title)?;
        let main = spec.main.clone().ok_or_else(|| eyre!("base without main"))?;
        let tips: Vec<String> = spec.deps.iter().map(|(_, t)| t.clone()).collect();
        let what = set.branch(&self.q.name);
        let base = match self.build(repo, &main, &tips, &format!("the base of {what}"))? {
            Ok(b) => b,
            Err((_, files)) => return self.park(n, ParkOp::BaseMerge, files, spec.key()),
        };
        let tip = match self.replay(repo, &base, &own, &what)? {
            Ok(t) => t,
            Err(files) => return self.park(n, ParkOp::Resync, files, spec.key()),
        };
        // GitHub closes a PR left with nothing of its own, and won't merge a
        // stack through a closed PR; so the empty branch is never pushed.
        if tip == base && graph::stacked(&self.st, n) {
            self.emptied.insert(n);
            return Ok(false);
        }
        let set = self.st.sets.get_mut(&n).unwrap();
        set.pending = Some(PendingPush {
            old_tip: std::mem::replace(&mut set.tip, tip),
            old_base: std::mem::replace(&mut set.base, spec),
            old_base_sha: std::mem::replace(&mut set.base_sha, base),
        });
        set.park = None;
        self.publish(n)
    }

    /// Would replaying `n` onto the tip of `p`, the set it sits on, leave
    /// nothing of its own? `None` when it would conflict.
    fn empty_on(&self, n: u32, p: u32) -> Result<Option<bool>> {
        let set = &self.st.sets[&n];
        let onto = &self.st.sets[&p].tip;
        let git = self.git(set.repo());
        match git.replay_tree(&set.base_sha, &set.tip, onto)? {
            Some(tree) => Ok(Some(tree == git.run(&["rev-parse", &format!("{onto}^{{tree}}")])?)),
            None => Ok(None),
        }
    }

    fn park(&mut self, n: u32, op: ParkOp, files: Vec<String>, on: String) -> Result<bool> {
        let (tried, awaiting) = (self.conflict_tried, self.awaiting);
        self.st.sets.get_mut(&n).unwrap().park = Some(Park { op, files, on, tried, awaiting });
        Ok(false)
    }

    /// Point the set's branch at its tip: always in the sync clone, and on
    /// origin when private sets are pushed or the set is public. A refused
    /// push puts back whatever the set had before (`pending`) and returns
    /// false; the rest of the pass carries on.
    pub fn publish(&mut self, n: u32) -> Result<bool> {
        let set = &self.st.sets[&n];
        let wanted = self.q.config.push.private_sets || set.pr.is_some() || set.remote.is_some();
        if wanted && set.remote.as_deref() != Some(set.tip.as_str()) {
            // The journal entry must reach disk before origin can change.
            self.save()?;
            let set = &self.st.sets[&n];
            let pushed = self
                .set_git(n)
                .push_lease("origin", &set.tip, &set.branch(&self.q.name), set.remote.as_deref());
            let set = self.st.sets.get_mut(&n).unwrap();
            match pushed {
                Ok(()) => set.remote = Some(set.tip.clone()),
                Err(_) => {
                    if let Some(p) = set.pending.take() {
                        set.tip = p.old_tip;
                        set.base = p.old_base;
                        set.base_sha = p.old_base_sha;
                    }
                    self.set_local_ref(n)?;
                    return Ok(false);
                }
            }
        }
        self.st.sets.get_mut(&n).unwrap().pending = None;
        self.set_local_ref(n)?;
        Ok(true)
    }

    fn set_local_ref(&self, n: u32) -> Result<()> {
        let set = &self.st.sets[&n];
        self.set_git(n)
            .run(&["update-ref", &format!("refs/heads/{}", set.branch(&self.q.name)), &set.tip])?;
        Ok(())
    }

    /// Note merges, closes and reviews on GitHub.
    pub fn observe_prs(&mut self, forge: &dyn Forge, report: &mut PassReport) -> Result<()> {
        let mut refetched = BTreeSet::new();
        let ids: Vec<u32> = self.st.sets.keys().copied().collect();
        for n in ids {
            let set = &self.st.sets[&n];
            let Some(pr) = &set.pr else { continue };
            if !matches!(set.status, SetStatus::Queued | SetStatus::Closed) {
                continue;
            }
            let repo = set.repo().to_string();
            let state = forge.pr_state(self.git(&repo).dir(), pr.number)?;
            // A merge that happened after this pass fetched would leave main
            // without it, and dependents would keep a base that lacks it.
            if state == PrState::Merged && refetched.insert(repo.clone()) {
                self.q.fetch(&repo)?;
            }
            let main = self.main_sha(&repo)?;
            let set = self.st.sets.get_mut(&n).unwrap();
            match (state, &set.status) {
                (PrState::Merged, _) => {
                    set.status = SetStatus::Merged;
                    set.merged_into = Some(main);
                    set.merged_seen_at = Some(now_secs());
                    set.park = None;
                    report.merged.push(n);
                }
                (PrState::Closed, SetStatus::Queued) => {
                    set.status = SetStatus::Closed;
                    report.closed.push(n);
                }
                (PrState::Open, SetStatus::Closed) => set.status = SetStatus::Queued,
                _ => {}
            }
            if set.status == SetStatus::Queued {
                let number = set.pr.as_ref().unwrap().number;
                let review = forge.pr_review(self.git(&repo).dir(), number)?;
                self.st.sets.get_mut(&n).unwrap().review = Some(review);
            }
        }
        Ok(())
    }

    /// Commits pushed to a set's branch from elsewhere — review fixes from
    /// its landing folder — become part of the set. A rewrite does not,
    /// unless it is GitHub rebasing a stack after a merge. Dependencies
    /// first, so a set sees the tip adopted under it.
    pub fn observe_pushes(&mut self, report: &mut PassReport) -> Result<()> {
        let name = self.q.name.clone();
        for n in graph::topo(&self.st) {
            let set = &self.st.sets[&n];
            if !set.is_open() {
                continue;
            }
            let Some(seen) = set.remote.clone() else { continue };
            let git = self.set_git(n);
            let remote = git.rev_parse(&format!("refs/remotes/origin/{}", branch(&name, n)))?;
            let public = graph::public(&self.st, n);
            if let Some(r) = &remote
                && *r != seen
                && !git.is_ancestor(&self.st.sets[&n].tip, r)?
                && let Some((base, base_sha)) = self.rebased_by_github(n, r)?
            {
                // A push that reached the branch after GitHub's rebase and
                // before this pass comes in with it.
                let moved_only = match &self.st.sets[&n].change {
                    Some(c) => git.replay_tree(&c.base, &c.tip, &base_sha)?.as_deref() == Some(git.tree(r)?.as_str()),
                    None => true,
                };
                let who = if moved_only { Vec::new() } else { git.authors(r, &[&base_sha])? };
                let set = self.st.sets.get_mut(&n).unwrap();
                set.base = base;
                set.base_sha = base_sha;
                set.tip = r.clone();
                set.remote = Some(r.clone());
                if !moved_only {
                    set.changed(ChangeBy::Pushed, who);
                }
                if set.park.as_ref().is_some_and(|p| p.op == ParkOp::Diverged) {
                    set.park = None;
                }
                report.adopted.push(n);
                continue;
            }
            let merged = match &remote {
                Some(r) if *r != seen && !public && git.is_ancestor(&self.st.sets[&n].tip, r)? => {
                    git.has_merges(&self.st.sets[&n].tip, r)?
                }
                _ => false,
            };
            if merged
                && let Some(r) = &remote
                && let Some(base) = self.merged_from_below(n, r)?
            {
                let who = git.authors(r, &[&self.st.sets[&n].tip, &base.deps[0].1])?;
                let set = self.st.sets.get_mut(&n).unwrap();
                set.base_sha = base.deps[0].1.clone();
                set.base = base;
                set.tip = r.clone();
                set.remote = Some(r.clone());
                set.changed(ChangeBy::MergedBelow, who);
                // Merging the set below by hand is also how someone settles
                // a conflict with it.
                if set
                    .park
                    .as_ref()
                    .is_some_and(|p| matches!(p.op, ParkOp::PushedMerge | ParkOp::Resync | ParkOp::BaseMerge))
                {
                    set.park = None;
                }
                report.adopted.push(n);
                continue;
            }
            let main = self.main_sha(self.st.sets[&n].repo())?;
            let set = self.st.sets.get_mut(&n).unwrap();
            match remote {
                None => set.remote = None,
                Some(r) if r == seen => {}
                // Any other merge cannot be replayed with its set; public
                // sets are never replayed, so only the others have to stop.
                Some(r) if merged => {
                    set.park = Some(Park {
                        op: ParkOp::PushedMerge,
                        files: Vec::new(),
                        on: r,
                        tried: false,
                        awaiting: false,
                    });
                }
                Some(r) => {
                    if git.is_ancestor(&set.tip, &r)? {
                        // A merge of main pushed by hand resolves the clash
                        // the set was parked on.
                        let resolved = match &set.park {
                            Some(p) if p.op == ParkOp::Diverged => true,
                            Some(p) if p.op == ParkOp::MainIntoPublic => git.is_ancestor(&p.on, &r)?,
                            _ => false,
                        };
                        let who = git.authors(&r, &[&set.tip, &main])?;
                        set.tip = r.clone();
                        set.remote = Some(r);
                        set.changed(ChangeBy::Pushed, who);
                        if resolved {
                            set.park = None;
                        }
                    } else {
                        set.park = Some(Park {
                            op: ParkOp::Diverged,
                            files: Vec::new(),
                            on: r,
                            tried: false,
                            awaiting: false,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// A merge of the set below pushed onto `n` (GitHub's "Update branch"
    /// does it) is the set brought up to that set's tip, as Rebase stack
    /// would: the base to record, when `r` brings in nothing but that tip
    /// and merges. A later replay squashes it, so what the merges settled
    /// or added is kept.
    fn merged_from_below(&self, n: u32, r: &str) -> Result<Option<BaseSpec>> {
        let set = &self.st.sets[&n];
        let [p] = graph::sits_on(&self.st, n)[..] else { return Ok(None) };
        let under = &self.st.sets[&p].tip;
        let git = self.set_git(n);
        let on_main = set.base.main.as_deref().map_or(Ok(true), |m| git.is_ancestor(m, under))?;
        if !graph::stacked(&self.st, n) || !on_main || !git.is_ancestor(under, r)? {
            return Ok(None);
        }
        let brought = git.run(&["rev-list", "--no-merges", r, &format!("^{}", set.tip), &format!("^{under}")])?;
        if !brought.is_empty() {
            return Ok(None);
        }
        Ok(Some(BaseSpec {
            main: set.base.main.clone(),
            deps: vec![(p, under.clone())],
        }))
    }

    /// When a set merges, GitHub rebases the linked branches above it onto
    /// what is left, dropping the merged commits. `r`, the branch's new tip,
    /// is taken as that rebase when it sits where the graph says the set
    /// now sits, and that is somewhere new. Once a set below has merged, a
    /// rewrite onto the right base is taken even if Choros got there first,
    /// since GitHub may push after Choros replayed the set. The base to
    /// record is what `desired_base` would give, so the next pass leaves the
    /// PR alone.
    fn rebased_by_github(&self, n: u32, r: &str) -> Result<Option<(BaseSpec, String)>> {
        let set = &self.st.sets[&n];
        if set.pr.is_none() || set.stack.is_none() {
            return Ok(None);
        }
        let git = self.set_git(n);
        let merged_below: Vec<&LandingSet> = graph::ancestors(&self.st, n)
            .iter()
            .map(|a| &self.st.sets[a])
            .filter(|a| a.status == SetStatus::Merged && a.merged_seen_at.is_some())
            .collect();
        match graph::sits_on(&self.st, n).as_slice() {
            // The set it sat on merged: GitHub moved it onto main.
            [] => {
                let main = self.main_sha(set.repo())?;
                let x = git.run(&["merge-base", r, &main])?;
                let moved_on = match &set.base.main {
                    Some(m) => *m != x && git.is_ancestor(m, &x)?,
                    None => x != set.base_sha,
                };
                // After Choros's own replay the base names no merged set, and
                // main may have moved on since GitHub's rebase: measure it
                // against the merged sets instead.
                let late = !moved_on && !merged_below.is_empty() && {
                    let mut past = true;
                    for a in &merged_below {
                        past &= a.base_sha != x && git.is_ancestor(&a.base_sha, &x)?;
                    }
                    past
                };
                // A merge commit leaves the merged set's commits on main, so
                // still holding them is fine; holding them off main is not.
                let mut dropped_merged = true;
                let held = set.base.deps.iter().map(|(_, t)| t).chain(merged_below.iter().map(|a| &a.tip));
                for t in held {
                    dropped_merged &= !git.is_ancestor(t, r)? || git.is_ancestor(t, &x)?;
                }
                Ok(((moved_on || late) && dropped_merged).then(|| {
                    let base = BaseSpec {
                        main: Some(x.clone()),
                        deps: Vec::new(),
                    };
                    (base, x)
                }))
            }
            // A set further down merged: GitHub moved the one under it too.
            [p] => {
                let under = self.st.sets[p].tip.clone();
                let was = set.base.deps.iter().find(|(d, _)| d == p).map(|(_, t)| t.as_str());
                let moved = (was != Some(under.as_str()) || !merged_below.is_empty()) && git.is_ancestor(&under, r)?;
                Ok(moved.then(|| {
                    let base = BaseSpec {
                        main: set.base.main.clone(),
                        deps: vec![(*p, under.clone())],
                    };
                    (base, under)
                }))
            }
            _ => Ok(None),
        }
    }

    /// Whether GitHub may still be rebasing linked `n` after a merge below.
    fn restacking(&self, n: u32) -> bool {
        let now = now_secs();
        self.st.sets[&n].stack.is_some()
            && graph::ancestors(&self.st, n).iter().any(|a| {
                let a = &self.st.sets[a];
                a.status == SetStatus::Merged
                    && a.merged_seen_at.is_some_and(|t| now.saturating_sub(t) < RESTACK_GRACE_SECS)
            })
    }

    /// Which GitHub stack each PR is in, and what its PR is based on. A
    /// linked PR is pointed at main by GitHub when the set below merges.
    pub fn observe_stacks(&mut self, forge: &dyn Forge) -> Result<()> {
        let repos: BTreeSet<String> = self
            .st
            .sets
            .values()
            .filter(|s| s.is_open() && s.pr.is_some())
            .filter(|s| self.q.config.stack.enabled || s.pr_base.is_some() || s.stack.is_some())
            .map(|s| s.repo().to_string())
            .collect();
        for repo in repos {
            let stacks = forge.stacks(self.git(&repo).dir())?;
            let main = self.main_branch(&repo)?;
            for set in self.st.sets.values_mut().filter(|s| s.is_open() && s.repo() == repo) {
                let Some(pr) = &set.pr else { continue };
                let found = stacks
                    .iter()
                    .find_map(|s| s.prs.iter().find(|(p, _)| *p == pr.number).map(|(_, base)| (s.number, base)));
                set.stack = found.map(|(s, _)| s);
                if let Some((_, base)) = found {
                    set.pr_base = (*base != main).then(|| base.clone());
                }
            }
        }
        Ok(())
    }

    /// A public set is only ever added to: main is merged in when the set
    /// conflicts with it or the repo insists on up-to-date branches. `None`:
    /// nothing was needed; otherwise whether it went through (a park or a
    /// refused push is `Some(false)`).
    pub fn update_public(&mut self, n: u32, settings: &RepoSettings) -> Result<Option<bool>> {
        let repo = self.st.sets[&n].repo().to_string();
        let git = self.git(&repo);
        let main = self.main_sha(&repo)?;
        let tip = self.st.sets[&n].tip.clone();
        let behind = !git.is_ancestor(&main, &tip)?;
        let needed = behind && (settings.require_up_to_date || !git.merge_conflicts(&main, &tip)?.is_empty());
        if !needed {
            return Ok(None);
        }
        let what = branch(&self.q.name, n);
        let main_branch = self.main_branch(&repo)?;
        git.checkout_detached(&tip)?;
        let step = git.merge(&main, &format!("Merge {main_branch} into {what}"))?;
        if let Some(files) = self.settle(&repo, step, &format!("merging {main_branch} into {what}"))? {
            return self.park(n, ParkOp::MainIntoPublic, files, main).map(Some);
        }
        let new_tip = git.head()?;
        let set = self.st.sets.get_mut(&n).unwrap();
        set.pending = Some(PendingPush {
            old_tip: std::mem::replace(&mut set.tip, new_tip),
            old_base: set.base.clone(),
            old_base_sha: set.base_sha.clone(),
        });
        // A set parked out of the merge head stays parked; that is another matter.
        if set.park.as_ref().is_some_and(|p| p.op == ParkOp::MainIntoPublic) {
            set.park = None;
        }
        self.publish(n).map(Some)
    }

    /// Rebuild every repo's merge head whose contents changed. Nothing in
    /// one repo waits on another's merge head on origin, so a push origin
    /// refuses is reported and tried again next pass, and the others go on.
    fn rebuild_merge_heads(&mut self, report: &mut PassReport) -> Result<()> {
        let repos: Vec<String> = self.st.repos.keys().cloned().collect();
        for repo in repos {
            if let Err(e) = self.build_merge_head(&repo)? {
                report.errors.push(format!("{repo}: pushing {}/merge-head failed: {e}", self.q.name));
            }
        }
        Ok(())
    }

    /// Rebuild `repo`'s merge head if what it should contain changed. A leaf
    /// that clashes with the others and is not resolved here is parked out
    /// of it (with what it built on), so one clash never stops the rest of
    /// the queue — or anyone landing on it.
    pub fn rebuild_merge_head(&mut self, repo: &str) -> Result<()> {
        self.build_merge_head(repo)?
    }

    /// `rebuild_merge_head`, with a refused push apart (the inner error),
    /// for a pass to carry on past.
    fn build_merge_head(&mut self, repo: &str) -> Result<Result<()>> {
        // What the merge head would hold with every set in: a set parked out
        // of it is retried only once that has changed.
        let parked_out: Vec<(u32, Park)> = self
            .st
            .sets
            .iter()
            .filter(|(_, s)| s.repo() == repo)
            .filter_map(|(n, s)| s.park.clone().filter(|p| p.op == ParkOp::MergeHead).map(|p| (*n, p)))
            .collect();
        for (n, _) in &parked_out {
            self.st.sets.get_mut(n).unwrap().park = None;
        }
        let main = self.root(repo)?;
        let full = self.composition(repo, &main).key();
        for (n, park) in parked_out {
            if park.on == full && !self.retries(&park) {
                self.st.sets.get_mut(&n).unwrap().park = Some(park);
            }
        }

        let what = format!("{}/merge-head", self.q.name);
        let git = self.git(repo);
        // A repo with nothing queued has main for a merge head, and origin
        // needs no copy of it: that would ask write access of a repo only
        // read. One that just drained still has a merge head out there, to
        // bring back to main.
        let pushed = self.repo_state(repo)?.merge_head.as_ref().is_some_and(|m| !m.composition.sets.is_empty());
        loop {
            let composition = self.composition(repo, &main);
            if self.repo_state(repo)?.merge_head.as_ref().is_some_and(|m| m.composition == composition) {
                return Ok(Ok(()));
            }
            let tips: Vec<String> = composition.sets.iter().map(|(_, t)| t.clone()).collect();
            match self.build(repo, &main, &tips, &what)? {
                Ok(sha) => {
                    git.run(&["update-ref", &format!("refs/heads/{what}"), &sha])?;
                    if self.q.config.push.merge_head && (pushed || !composition.sets.is_empty()) {
                        if let Err(e) = git.push_force("origin", &sha, &what) {
                            return Ok(Err(e));
                        }
                    }
                    self.st.repos.get_mut(repo).unwrap().merge_head = Some(MergeHead { sha, composition });
                    return Ok(Ok(()));
                }
                Err((i, files)) => {
                    let (n, with) = self.clash_culprit(repo, &composition, i)?;
                    let set = self.st.sets.get_mut(&n).unwrap();
                    set.park = Some(Park {
                        op: ParkOp::MergeHead,
                        files,
                        on: full.clone(),
                        tried: self.conflict_tried,
                        awaiting: self.awaiting,
                    });
                    // So the same set is the one parked when the pair
                    // meets again, whatever has landed on the other since.
                    if let Some(with) = with.filter(|m| !set.conflicts_with.contains(m)) {
                        set.conflicts_with.push(with);
                    }
                }
            }
        }
    }

    /// Leaf `i` would not merge onto the leaves before it. Of the pair that
    /// clash, the one to park, and the other: the one already known to
    /// clash with the other's work (it lists it, or something under it, in
    /// `conflicts_with`); failing that, the newer one, since the older was
    /// there first.
    fn clash_culprit(&self, repo: &str, composition: &Composition, i: usize) -> Result<(u32, Option<u32>)> {
        let git = self.git(repo);
        let (n, tip) = &composition.sets[i];
        let Some((m, _)) = composition.sets[..i]
            .iter()
            .find(|(_, t)| !git.merge_conflicts(t, tip).unwrap_or_default().is_empty())
        else {
            return Ok((*n, None));
        };
        let knows = |a: u32, b: u32| {
            let mut under = graph::ancestors(&self.st, b);
            under.insert(b);
            self.st.sets[&a].conflicts_with.iter().any(|c| under.contains(c))
        };
        let parked = if knows(*m, *n) {
            *m
        } else if knows(*n, *m) {
            *n
        } else {
            (*n).max(*m)
        };
        Ok((parked, Some(if parked == *n { *m } else { *n })))
    }

    /// A merge head's contents: main and the repo's live leaves.
    fn composition(&self, repo: &str, main: &str) -> Composition {
        let live = graph::live_in(&self.st, repo);
        Composition {
            main: main.to_string(),
            sets: graph::leaves(&self.st, &live)
                .into_iter()
                .map(|n| (n, self.st.sets[&n].tip.clone()))
                .collect(),
        }
    }

    /// Open `n`'s PR on main, or, for a stacked PR, on the branch of the
    /// set `on` it sits on.
    pub fn open_pr(&mut self, n: u32, on: Option<u32>, forge: &dyn Forge) -> Result<()> {
        let set = self.st.sets[&n].clone();
        let git = self.git(set.repo());
        let branch = set.branch(&self.q.name);
        if set.remote.as_deref() != Some(set.tip.as_str()) {
            // A PR needs its branch on origin, whatever private_sets says.
            self.save()?;
            git.push_lease("origin", &set.tip, &branch, set.remote.as_deref())?;
            self.st.sets.get_mut(&n).unwrap().remote = Some(set.tip.clone());
        }
        let title = self.q.pr_title(&set)?;
        // A PR opened by a pass that died before saving is still there; GitHub
        // would refuse a second one for the same branch.
        let pr_base = on.map(|p| self.st.sets[&p].branch(&self.q.name));
        if let Some(pr) = forge.find_open_pr(git.dir(), &branch)? {
            let set = self.st.sets.get_mut(&n).unwrap();
            set.pr = Some(pr);
            set.pr_base = pr_base;
            return Ok(());
        }
        let main = self.main_branch(set.repo())?;
        let mut body = match &set.body {
            Some(b) => b.clone(),
            // A nicety: if GitHub can't say, the PR still opens.
            None => forge.pr_template(git.dir()).ok().flatten().unwrap_or_default(),
        };
        if !set.replaces.is_empty() {
            let prs: Vec<String> = set.replaces.iter().map(|p| format!("#{p}")).collect();
            body = format!("Replaces {}, closed to change what this waits on.\n\n{body}", prs.join(", "));
        }
        let pr = forge.create_pr(
            git.dir(),
            &PrRequest {
                head: &branch,
                base: pr_base.as_deref().unwrap_or(&main),
                title: &title,
                body: &body,
                draft: self.q.config.pr.draft,
            },
        )?;
        let set = self.st.sets.get_mut(&n).unwrap();
        set.pr = Some(pr);
        set.pr_base = pr_base;
        Ok(())
    }

    /// Open stacked PRs while the cap allows, the longest line first, and
    /// link each into its stack. Errors are reported, never fatal: a PR
    /// left unlinked is linked by a later pass.
    fn open_stacked(&mut self, forge: &dyn Forge, report: &mut PassReport) {
        let mut tried = BTreeSet::new();
        let mut ready: BTreeMap<String, bool> = BTreeMap::new();
        loop {
            let pick = self
                .stack_candidates()
                .into_iter()
                .filter(|(n, _, _)| !tried.contains(n))
                .max_by_key(|(n, _, line)| (*line, std::cmp::Reverse(*n)));
            let Some((n, p, _)) = pick else { break };
            tried.insert(n);
            let repo = self.st.sets[&n].repo().to_string();
            let dir = self.git(&repo).dir().to_path_buf();
            let ok = *ready.entry(repo.clone()).or_insert_with(|| match forge.stacks_ready(&dir) {
                Ok(()) => true,
                Err(e) => {
                    report.errors.push(format!("{repo}: no stacked PRs: {e}"));
                    false
                }
            });
            if !ok {
                continue;
            }
            if let Err(e) = self.open_pr(n, Some(p), forge) {
                report.errors.push(format!("landing-{n}: opening its stacked PR failed: {e}"));
                continue;
            }
            report.stacked.push(n);
            if let Err(e) = self.link(n, p, forge) {
                report.errors.push(format!("landing-{n}: linking its PR into a stack failed: {e}"));
            }
        }
    }

    /// Put `n`'s PR on top of the stack `p`'s is in, or start one with them.
    fn link(&mut self, n: u32, p: u32, forge: &dyn Forge) -> Result<()> {
        let (under, top) = (&self.st.sets[&p], &self.st.sets[&n]);
        let (Some(under_pr), Some(pr)) = (&under.pr, &top.pr) else {
            return Ok(());
        };
        let dir = self.git(top.repo()).dir().to_path_buf();
        let stack = match under.stack {
            Some(s) => forge.link_stack(&dir, Some(s), &[pr.number])?,
            None => forge.link_stack(&dir, None, &[under_pr.number, pr.number])?,
        };
        self.st.sets.get_mut(&p).unwrap().stack = Some(stack);
        self.st.sets.get_mut(&n).unwrap().stack = Some(stack);
        Ok(())
    }

    /// A stacked PR that never got linked (a pass died, or `gh stack`
    /// failed) is linked now, if the set it sits on still has its PR.
    fn link_unlinked(&mut self, forge: &dyn Forge, report: &mut PassReport) {
        let name = self.q.name.clone();
        for n in graph::topo(&self.st) {
            let set = &self.st.sets[&n];
            if !graph::stacked(&self.st, n) || set.stack.is_some() {
                continue;
            }
            let under = self
                .st
                .sets
                .values()
                .find(|s| s.is_open() && s.pr.is_some() && set.pr_base.as_deref() == Some(s.branch(&name).as_str()))
                .map(|s| s.n);
            // As for a new stacked PR: under an unlinked one, linking would
            // start a second stack.
            let under = under.filter(|p| graph::public(&self.st, *p) || self.st.sets[p].stack.is_some());
            if let Some(p) = under
                && let Err(e) = self.link(n, p, forge)
            {
                report.errors.push(format!("landing-{n}: linking its PR into a stack failed: {e}"));
            }
        }
    }

    /// Sets that may get a stacked PR now, each with the set it would sit
    /// on and the length of its line: the stack under it, itself, and the
    /// longest chain of sets built on it.
    fn stack_candidates(&self) -> Vec<(u32, u32, usize)> {
        let mut out = Vec::new();
        for n in graph::live(&self.st) {
            if self.st.sets[&n].pr.is_some() {
                continue;
            }
            let Some(p) = self.stack_spot(n) else { continue };
            if crate::opening::stack_ready(&self.st, &self.q.config, n, p).is_err() {
                continue;
            }
            let below = graph::ancestors(&self.st, n)
                .into_iter()
                .filter(|a| self.st.sets[a].is_open())
                .count();
            out.push((n, p, below + 1 + self.longest_chain_on(n)));
        }
        out
    }

    fn stack_spot(&self, n: u32) -> Option<u32> {
        crate::opening::stack_spot(&self.st, &self.q.name, n, &self.cross_merged()).ok()
    }

    /// How many open sets, each sitting on the one before, build on `n`
    /// at most.
    fn longest_chain_on(&self, n: u32) -> usize {
        self.st
            .sets
            .values()
            .filter(|s| s.is_open() && graph::sits_on(&self.st, s.n) == [n])
            .map(|s| 1 + self.longest_chain_on(s.n))
            .max()
            .unwrap_or(0)
    }

    /// GitHub won't move an unlinked PR when the set below merges; once its
    /// set has been replayed onto main, point the PR there.
    fn retarget_unlinked(&mut self, forge: &dyn Forge, report: &mut PassReport) {
        for n in graph::topo(&self.st) {
            let set = &self.st.sets[&n];
            if !graph::stacked(&self.st, n)
                || set.stack.is_some()
                || set.park.is_some()
                || !graph::unmerged_deps(&self.st, n).is_empty()
                || !set.base.deps.is_empty()
            {
                continue;
            }
            let repo = set.repo().to_string();
            let number = set.pr.as_ref().unwrap().number;
            let main = match self.main_branch(&repo) {
                Ok(m) => m,
                Err(e) => {
                    report.errors.push(format!("landing-{n}: {e}"));
                    continue;
                }
            };
            match forge.set_pr_base(self.git(&repo).dir(), number, &main) {
                Ok(()) => self.st.sets.get_mut(&n).unwrap().pr_base = None,
                Err(e) => report.errors.push(format!("landing-{n}: pointing its PR at {main} failed: {e}")),
            }
        }
    }

    /// A stacked set whose replay left it with nothing of its own. Its
    /// change is all in the set it sits on (a fix there did the same), so
    /// it leaves the queue and its tasks go with that set: its labels and
    /// sessions, which are how other tools find a set's tasks, are added
    /// there. With nothing under it, its change is already on main, and it
    /// is merged. Either way its PR is closed, and the PRs on it move down;
    /// GitHub won't change a stacked PR's base, so the stack is dissolved
    /// first and linked again later in the pass.
    fn fold_into_below(&mut self, n: u32, forge: &dyn Forge, report: &mut PassReport) {
        let name = self.q.name.clone();
        let p = match graph::sits_on(&self.st, n)[..] {
            [p] => Some(p),
            _ => None,
        };
        let set = &self.st.sets[&n];
        let repo = set.repo().to_string();
        let dir = self.git(&repo).dir().to_path_buf();
        let fail = |report: &mut PassReport, e: color_eyre::Report| {
            report.errors.push(format!("landing-{n}: closing its emptied PR failed: {e}"));
        };
        if let Some(stack) = set.stack {
            if let Err(e) = forge.unstack(&dir, stack) {
                return fail(report, e);
            }
            for s in self.st.sets.values_mut().filter(|s| s.stack == Some(stack)) {
                s.stack = None;
            }
        }
        let note = match p {
            Some(p) => {
                // Onto main instead, the pass moves them once replayed.
                let below = self.st.sets[&p].branch(&name);
                let mine = self.st.sets[&n].branch(&name);
                let on_it: Vec<u32> = self
                    .st
                    .sets
                    .values()
                    .filter(|s| s.is_open() && s.pr_base.as_deref() == Some(mine.as_str()))
                    .map(|s| s.n)
                    .collect();
                for m in on_it {
                    let pr = self.st.sets[&m].pr.as_ref().unwrap().number;
                    if let Err(e) = forge.set_pr_base(&dir, pr, &below) {
                        return fail(report, e);
                    }
                    self.st.sets.get_mut(&m).unwrap().pr_base = Some(below.clone());
                }
                match &self.st.sets[&p].pr {
                    Some(b) => format!("Everything here is now in #{}, which this sat on.", b.number),
                    None => format!("Everything here is now in {below}, which this sat on."),
                }
            }
            None => "Everything here is already on main.".to_string(),
        };
        let pr = self.st.sets[&n].pr.as_ref().unwrap().number;
        if let Err(e) = forge.close_pr(&dir, pr, &note) {
            return fail(report, e);
        }
        let Some(p) = p else {
            let main = match self.main_sha(&repo) {
                Ok(m) => m,
                Err(e) => return fail(report, e),
            };
            let set = self.st.sets.get_mut(&n).unwrap();
            set.status = SetStatus::Merged;
            set.merged_into = Some(main);
            report.merged.push(n);
            report.already_on_main.push(n);
            return;
        };
        let (labels, sessions) = (self.st.sets[&n].labels.clone(), self.st.sets[&n].sessions.clone());
        let under = self.st.sets.get_mut(&p).unwrap();
        for l in labels {
            if !under.labels.contains(&l) {
                under.labels.push(l);
            }
        }
        for s in sessions {
            if !under.sessions.iter().any(|u| u.source == s.source) {
                under.sessions.push(s);
            }
        }
        graph::splice_out(&mut self.st, n);
        // What sat on it now sits on the set that took its work in: its
        // footing moved, it wasn't lost (see `to_replay`).
        for set in self.st.sets.values_mut() {
            for (d, _) in set.base.deps.iter_mut().filter(|(d, _)| *d == n) {
                *d = p;
            }
        }
        let set = self.st.sets.get_mut(&n).unwrap();
        set.status = SetStatus::Dropped;
        set.park = None;
        report.folded.push(n);
    }

    /// A dropped set's branch goes once no open PR is based on it: GitHub
    /// closes a PR whose base branch is deleted.
    fn prune_dropped(&mut self, report: &mut PassReport) {
        let name = self.q.name.clone();
        let gone: Vec<u32> = self
            .st
            .sets
            .values()
            .filter(|s| s.status == SetStatus::Dropped && s.remote.is_some())
            .filter(|d| {
                let b = d.branch(&name);
                !self.st.sets.values().any(|s| s.is_open() && s.pr_base.as_deref() == Some(b.as_str()))
            })
            .map(|s| s.n)
            .collect();
        for n in gone {
            let git = self.set_git(n);
            let b = branch(&name, n);
            let on_origin = git.rev_parse(&format!("refs/remotes/origin/{b}")).ok().flatten().is_some();
            if !on_origin {
                self.st.sets.get_mut(&n).unwrap().remote = None;
                continue;
            }
            match git.delete_remote_branch("origin", &b) {
                Ok(()) => self.st.sets.get_mut(&n).unwrap().remote = None,
                Err(e) => report.errors.push(format!("landing-{n}: deleting its dropped branch failed: {e}")),
            }
        }
    }

    /// Whether a dependency in another queue has merged.
    pub fn cross_merged(&self) -> impl Fn(&str, u32) -> bool + '_ {
        |queue, n| crate::queue::merged_in(&self.q.trunk, queue, n)
    }

    /// The daemon's pass, minus the lock and fetch `begin` already did.
    pub fn pass(&mut self, forge: &dyn Forge) -> Result<PassReport> {
        let mut report = PassReport::default();
        self.st.last_pass = Some(crate::state::now_secs());
        // Whatever is still wanted is asked for again as the pass meets it.
        self.st.pending.clear();
        let was_behind: BTreeSet<u32> =
            self.st.sets.keys().copied().filter(|n| graph::behind_in_stack(&self.st, *n).is_some()).collect();
        self.observe_prs(forge, &mut report)?;
        if let Err(e) = self.observe_stacks(forge) {
            report.errors.push(format!("reading GitHub's stacks failed: {e}"));
        }
        self.observe_pushes(&mut report)?;
        // GitHub unreachable: build on what was last seen.
        if let Err(e) = self.observe_diffbase(forge) {
            report.errors.push(format!("checking the diffbase's PRs failed: {e}"));
        }
        self.rebuild_diffbase()?;
        if self.st.diffbase.park.is_some() {
            report.diffbase_parked = true;
            self.tend_landings(&report);
            return Ok(report);
        }

        let mut settings: BTreeMap<String, RepoSettings> = BTreeMap::new();
        for n in graph::topo(&self.st) {
            // A closed PR holds what builds on it until it is reopened or
            // dropped: replaying them now would take its work, and what it
            // sat on, out from under them.
            if graph::ancestors(&self.st, n)
                .iter()
                .any(|a| self.st.sets.get(a).is_some_and(|s| s.status == SetStatus::Closed))
            {
                continue;
            }
            if graph::ancestors(&self.st, n)
                .into_iter()
                .any(|a| self.st.sets.get(&a).is_some_and(|s| s.is_open()) && graph::blocked(&self.st, a))
            {
                continue;
            }
            let set = &self.st.sets[&n];
            if set.status != SetStatus::Queued {
                continue;
            }
            // GitHub is rebasing the linked line above a merge; give it
            // time. That covers a PR GitHub has already put on main but not
            // yet rebased, which would otherwise count as public.
            if self.restacking(n) {
                continue;
            }
            if graph::public(&self.st, n) {
                let repo = set.repo().to_string();
                if set.park.as_ref().is_some_and(|p| {
                    p.op == ParkOp::MainIntoPublic
                        && p.on == self.main_sha(&repo).unwrap_or_default()
                        && !self.retries(p)
                }) {
                    continue;
                }
                if !settings.contains_key(&repo) {
                    let got = forge.settings(self.git(&repo).dir(), &self.main_branch(&repo)?)?;
                    settings.insert(repo.clone(), got);
                }
                match self.update_public(n, &settings[&repo])? {
                    None => {}
                    Some(true) => report.updated_public.push(n),
                    Some(false) if self.st.sets[&n].park.is_some() => report.parked.push(n),
                    Some(false) => report.push_failed.push(n),
                }
                continue;
            }
            if set.park.as_ref().is_some_and(|p| matches!(p.op, ParkOp::Diverged | ParkOp::PushedMerge)) {
                continue;
            }
            // Only GitHub's Rebase stack keeps a stacked PR's approvals, and
            // there is no API for it: wait for someone to press it, and take
            // its push. Once Choros has replayed the set below, though, the
            // line is Choros's to carry on. A set the move would leave with
            // nothing of its own folds as usual, since GitHub would close its
            // PR; one it conflicts with is re-synced as usual, since the
            // button can't resolve a conflict.
            if let Some(p) = graph::behind_in_stack(&self.st, n).filter(|p| !report.resynced.contains(p)) {
                match self.empty_on(n, p)? {
                    Some(true) => {
                        self.fold_into_below(n, forge, &mut report);
                        continue;
                    }
                    Some(false) => {
                        if !was_behind.contains(&n) {
                            report.behind_in_stack.push(n);
                        }
                        continue;
                    }
                    None => {}
                }
            }
            let spec = self.desired_base(n)?;
            let set = &self.st.sets[&n];
            if set.park.as_ref().is_some_and(|p| p.on == spec.key() && !self.retries(p)) {
                continue;
            }
            // Parked out of the merge head, a set still follows its base: on
            // a stale one, it would clash in every merge-head build.
            let parked_on_base = set.park.as_ref().is_some_and(|p| p.op != ParkOp::MergeHead);
            if spec == set.base && !parked_on_base {
                continue;
            }
            if self.resync(n, spec)? {
                report.resynced.push(n);
            } else if self.emptied.remove(&n) {
                self.fold_into_below(n, forge, &mut report);
            } else if self.st.sets[&n].park.is_some() {
                report.parked.push(n);
            } else {
                report.push_failed.push(n);
            }
        }

        self.rebuild_merge_heads(&mut report)?;
        let parked_out: Vec<u32> = self
            .st
            .sets
            .iter()
            .filter(|(n, s)| s.park.as_ref().is_some_and(|p| p.op == ParkOp::MergeHead) && !report.parked.contains(n))
            .map(|(n, _)| *n)
            .collect();
        report.parked.extend(parked_out);

        let cross = |queue: &str, n: u32| self.cross_merged()(queue, n);
        let front: Vec<u32> = graph::front(&self.st, &cross)
            .into_iter()
            .filter(|n| self.st.sets[n].pr.is_none())
            .collect();
        let waiting = self.diffbase_waiting()?;
        for n in front {
            // A set reaches the front on a base of main; one still built on
            // its merged dependencies, or on the diffbase, waits for the
            // re-sync above.
            let set = &self.st.sets[&n];
            let main = self.main_sha(set.repo())?;
            let git = self.set_git(n);
            let base = &set.base;
            if waiting
                || !base.deps.is_empty()
                || !base.main.as_deref().is_some_and(|m| git.is_ancestor(m, &main).unwrap_or(false))
            {
                continue;
            }
            // Everything it had reached main some other way: nothing is left
            // to review, so it is done as if its PR had merged.
            if set.tip == set.base_sha {
                let set = self.st.sets.get_mut(&n).unwrap();
                set.status = SetStatus::Merged;
                set.merged_into = Some(main);
                report.merged.push(n);
                report.already_on_main.push(n);
                continue;
            }
            match self.open_pr(n, None, forge) {
                Ok(()) => report.opened.push(n),
                Err(e) => report.errors.push(format!("landing-{n}: opening its PR failed: {e}")),
            }
        }
        self.retarget_unlinked(forge, &mut report);
        if self.q.config.stack.enabled && !waiting {
            self.open_stacked(forge, &mut report);
        }
        if self.q.config.stack.enabled {
            self.link_unlinked(forge, &mut report);
        }
        self.prune_dropped(&mut report);
        self.tend_landings(&report);
        Ok(report)
    }

    /// Keep landing folders in step: a clean one follows its set when the
    /// engine moves it; a merged set's folder goes to the archive. Dirty
    /// folders are left alone (status flags them). Best-effort: a landing
    /// folder is a convenience, never a reason to fail a pass.
    fn tend_landings(&self, report: &PassReport) {
        for n in report.resynced.iter().chain(&report.updated_public).chain(&report.adopted) {
            let repo = self.st.sets[n].repo();
            let dir = self.q.landing_dir(*n).join(repo);
            if !dir.exists() {
                continue;
            }
            let landing = Git::new(&dir);
            let branch = branch(&self.q.name, *n);
            let on_branch = landing
                .run(&["branch", "--show-current"])
                .is_ok_and(|b| b == branch);
            if !on_branch || !landing.is_clean_tracked().unwrap_or(false) {
                continue;
            }
            let refspec = format!("+refs/heads/{branch}:refs/choros/latest");
            if landing.fetch(self.q.sync_dir(repo).to_str().unwrap_or_default(), &[&refspec]).is_ok() {
                let _ = landing.reset_hard("refs/choros/latest");
            }
        }
        for n in &report.merged {
            let src = self.q.landing_dir(*n);
            let dst = self.q.archived_landing_dir(*n);
            if src.exists() && !dst.exists() {
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::rename(&src, &dst);
            }
        }
    }

    /// Mark every park as worth retrying, for `choros queue resolve`.
    pub fn retries_parked(&self) -> bool {
        self.handler.as_deref().is_some_and(|h| h.retries_parked())
    }

    /// Whether to try `park`'s operation again though its inputs are the
    /// same: when asked to, or when no one has had a go at it yet.
    fn retries(&self, park: &Park) -> bool {
        self.retries_parked() || (self.handler.is_some() && !park.tried) || park.awaiting
    }

    pub fn unpark_conflicts(&mut self) {
        for set in self.st.sets.values_mut() {
            if set.park.as_ref().is_some_and(|p| p.op != ParkOp::Diverged) {
                set.park = None;
            }
        }
    }

    /// Settle a set whose branch was rewritten on origin by taking origin's
    /// version, provided it still sits on the set's base.
    pub fn accept_diverged(&mut self, n: u32) -> Result<()> {
        let git = self.set_git(n);
        let set = self.st.sets.get_mut(&n).unwrap();
        let Some(Park { op: ParkOp::Diverged, on, .. }) = set.park.clone() else {
            return Ok(());
        };
        if !git.is_ancestor(&set.base_sha, &on)? {
            return Err(eyre!(
                "origin's {} no longer sits on its base; drop the set or fix the branch",
                set.branch(&self.q.name)
            ));
        }
        let who = git.authors(&on, &[&set.base_sha])?;
        set.tip = on.clone();
        set.remote = Some(on);
        set.park = None;
        set.changed(ChangeBy::Rewritten, who);
        Ok(())
    }

    /// What a new set in `repo` depends on: everything live there.
    pub fn next_dep_set(&self, repo: &str) -> Vec<Dep> {
        graph::live_in(&self.st, repo).into_iter().map(Dep::Set).collect()
    }
}

fn agent_slot(st: &RepoState, rotate_after: u32) -> AgentSlot {
    match &st.agent {
        Some(s) if s.runs < rotate_after => AgentSlot {
            id: s.id.clone(),
            fresh: false,
        },
        _ => AgentSlot {
            id: crate::uuid::v4(),
            fresh: true,
        },
    }
}

/// Make each mended file what it is in `tree`.
fn take_tree(git: &Git, tree: &str, mended: &mut [Mended]) -> Result<()> {
    for m in mended {
        m.result = git.rev_parse_any(&format!("{tree}:{}", m.path))?;
    }
    Ok(())
}

/// Only a session that was actually started is worth resuming next time.
fn record_session(st: &mut RepoState, slot: &AgentSlot) {
    if !slot.fresh {
        if let Some(s) = &mut st.agent {
            s.runs += 1;
        }
        return;
    }
    let mut previous = Vec::new();
    if let Some(old) = st.agent.take() {
        previous = old.previous;
        previous.push(old.id);
    }
    st.agent = Some(AgentSession {
        id: slot.id.clone(),
        runs: 1,
        previous,
    });
}

/// Earlier resolutions that touched any of `files`, newest first.
pub(crate) fn recorded_for(git: &Git, st: &RepoState, files: &[String]) -> Vec<String> {
    let wanted: BTreeSet<&String> = files.iter().collect();
    st.resolutions
        .iter()
        .rev()
        .filter(|r| r.files.iter().any(|f| wanted.contains(f)))
        .take(3)
        .filter_map(|r| git.remerge_diff(&r.commit).ok())
        .collect()
}
