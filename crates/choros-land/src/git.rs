//! Git as the engine needs it: detached-HEAD replays and merges that report
//! conflicts instead of failing, and pushes guarded by an explicit lease.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use choros_core::process::{self, output_limited};
use color_eyre::eyre::{Result, eyre};

pub struct Git {
    dir: PathBuf,
    /// The sync clone is Choros's own: the user's hooks and signing setup
    /// must not run (or prompt) in the middle of an unattended replay.
    owned: bool,
}

/// The result of a step that may stop on a conflict, leaving it in progress.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Clean,
    Conflict(Vec<String>),
}

impl Git {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            owned: false,
        }
    }

    pub fn owned(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            owned: true,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.dir);
        if self.owned {
            cmd.args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false"]);
        }
        // Never block on an editor: every message is given on the command line.
        cmd.env("GIT_EDITOR", "true");
        cmd
    }

    fn output(&self, args: &[&str]) -> Result<Output> {
        Ok(self.command().args(args).output()?)
    }

    /// `run` for output where a leading or trailing blank matters.
    fn run_raw(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        self.finish(args, out).map(|_| text)
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        self.finish(args, out)
    }

    /// `run` for a command that talks to a remote: one that hangs on a dead
    /// connection would hold the queue's lock for good, so it is stopped.
    pub fn remote(&self, args: &[&str]) -> Result<String> {
        let mut cmd = self.command();
        cmd.args(args);
        let out = output_limited(cmd, process::NETWORK)?;
        self.finish(args, out)
    }

    fn finish(&self, args: &[&str], out: Output) -> Result<String> {
        if !out.status.success() {
            return Err(eyre!(
                "git {} failed in {}:\n{}",
                args.join(" "),
                self.dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.output(args)?.status.success())
    }

    pub fn rev_parse(&self, rev: &str) -> Result<Option<String>> {
        let out = self.output(&["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])?;
        Ok(out
            .status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    /// `rev_parse` for what may name a blob or a tree.
    pub fn rev_parse_any(&self, rev: &str) -> Result<Option<String>> {
        let out = self.output(&["rev-parse", "--verify", "--quiet", rev])?;
        Ok(out
            .status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    pub fn sha(&self, rev: &str) -> Result<String> {
        self.rev_parse(rev)?
            .ok_or_else(|| eyre!("no commit {rev} in {}", self.dir.display()))
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        self.succeeds(&["merge-base", "--is-ancestor", ancestor, of])
    }

    /// Commits in `base..tip`, oldest first.
    pub fn commits(&self, base: &str, tip: &str) -> Result<Vec<String>> {
        let out = self.run(&["rev-list", "--reverse", &format!("{base}..{tip}")])?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// What a replay of `base..tip` cherry-picks: its commits, oldest first.
    /// Merges that only brought something in (main, the set below) and
    /// settled nothing are left out, as the new base brings that in again,
    /// so the set keeps its own commits and who wrote them. A merge that
    /// settled a conflict or added work can't be picked and can't be left
    /// out, so then it is one commit of the whole change, named `message`,
    /// taken against `base` with what the merges brought in already in it,
    /// so that is not replayed as the set's own.
    pub fn replayable(&self, base: &str, tip: &str, message: &str) -> Result<Vec<String>> {
        if !self.has_merges(base, tip)? {
            return self.commits(base, tip);
        }
        let mut from = base.to_string();
        let parents = self.run(&["rev-list", "--merges", "--reverse", "--format=%P", "--no-commit-header", &format!("{base}..{tip}")])?;
        for line in parents.lines() {
            let mut ps = line.split_whitespace();
            let first = ps.next().unwrap_or_default();
            for brought in ps {
                if self.is_ancestor(brought, &from)? || self.forked_inside(base, first, brought)? {
                    continue;
                }
            let out = self.output(&["merge-tree", "--write-tree", "--no-messages", &from, brought])?;
            if !out.status.success() {
                return Err(eyre!("{message}: can't tell its own work from what its merges brought in ({brought:.12})"));
            }
                let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
                from = self.run(&["commit-tree", &tree, "-p", &from, "-p", brought, "-m", "what its merges brought in"])?;
            }
        }
        if let Some(own) = self.own_past_clean_merges(base, tip)?
            && self.picks_make(&from, &own, tip)?
        {
            return Ok(own);
        }
        let tree = format!("{tip}^{{tree}}");
        Ok(vec![self.run(&["commit-tree", &tree, "-p", &from, "-m", message])?])
    }

    /// `base..tip`'s own commits, oldest first, if each of its merges is of
    /// two parents and is just what git makes of them; else `None`.
    fn own_past_clean_merges(&self, base: &str, tip: &str) -> Result<Option<Vec<String>>> {
        let merges = self.run(&["rev-list", "--merges", "--format=%T %P", "--no-commit-header", &format!("{base}..{tip}")])?;
        let mut not = vec![format!("^{base}")];
        for line in merges.lines() {
            let [tree, first, brought] = line.split_whitespace().collect::<Vec<_>>()[..] else { return Ok(None) };
            let out = self.output(&["merge-tree", "--write-tree", "--no-messages", first, brought])?;
            if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != tree {
                return Ok(None);
            }
            if !self.forked_inside(base, first, brought)? {
                not.push(format!("^{brought}"));
            }
        }
        let mut args = vec!["rev-list", "--reverse", "--no-merges", tip];
        args.extend(not.iter().map(String::as_str));
        let own: Vec<String> = self.run(&args)?.lines().map(str::to_string).collect();
        // Commits not grown from base are someone else's: older copies of
        // the set below's, from before it was rewritten under this one.
        let range = format!("{base}..{tip}");
        let mut grown = vec!["rev-list", "--count", "--no-merges", "--ancestry-path", range.as_str()];
        grown.extend(not[1..].iter().map(String::as_str));
        if self.run(&grown)?.trim() != own.len().to_string() {
            return Ok(None);
        }
        Ok(Some(own))
    }

    /// Whether a merge's two sides parted after `base`: both are the set's
    /// own work, as a `git pull` without rebase leaves it, and neither was
    /// brought in.
    fn forked_inside(&self, base: &str, first: &str, brought: &str) -> Result<bool> {
        let out = self.output(&["merge-base", first, brought])?;
        if !out.status.success() {
            return Ok(false);
        }
        Ok(!self.is_ancestor(String::from_utf8_lossy(&out.stdout).trim(), base)?)
    }

    /// Whether picking `own` onto `from` ends where `tip` is, so that
    /// nothing a merge brought in is taken for the set's own work or lost.
    fn picks_make(&self, from: &str, own: &[String], tip: &str) -> Result<bool> {
        let mut at = from.to_string();
        for c in own {
            let Some(tree) = self.replay_tree(&format!("{c}^"), c, &at)? else { return Ok(false) };
            at = self.run(&["commit-tree", &tree, "-p", &at, "-m", "pick"])?;
        }
        Ok(self.tree(&at)? == self.tree(tip)?)
    }

    /// Who wrote the commits `tip` has and none of `not` do, each named once.
    pub fn authors(&self, tip: &str, not: &[&str]) -> Result<Vec<String>> {
        let not: Vec<String> = not.iter().map(|n| format!("^{n}")).collect();
        let mut args = vec!["log", "--format=%an", tip];
        args.extend(not.iter().map(String::as_str));
        let out = self.run(&args)?;
        let names: std::collections::BTreeSet<&str> = out.lines().filter(|l| !l.is_empty()).collect();
        Ok(names.into_iter().map(str::to_string).collect())
    }

    /// Point each ref at its commit, in one git process.
    pub fn update_refs(&self, refs: &[(String, &str)]) -> Result<()> {
        let lines: String = refs.iter().map(|(name, sha)| format!("update {name} {sha}\n")).collect();
        self.update_refs_stdin(&lines)
    }

    /// `git update-ref --stdin`: every line applies, or none does.
    pub fn update_refs_stdin(&self, lines: &str) -> Result<()> {
        use std::io::Write;
        if lines.is_empty() {
            return Ok(());
        }
        let args = ["update-ref", "--stdin"];
        let mut child = self
            .command()
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(lines.as_bytes())?;
        let out = child.wait_with_output()?;
        self.finish(&args, out).map(|_| ())
    }

    /// Every ref under `prefix` (which ends in `/`), by the rest of its
    /// name. A symbolic ref (`origin/HEAD`) is left out.
    pub fn refs_under(&self, prefix: &str) -> Result<BTreeMap<String, String>> {
        let out = self.run(&["for-each-ref", "--format=%(objectname) %(symref) %(refname)", prefix])?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let mut parts = l.splitn(3, ' ');
                let (sha, symref, name) = (parts.next()?, parts.next()?, parts.next()?);
                if !symref.is_empty() {
                    return None;
                }
                Some((name.strip_prefix(prefix)?.to_string(), sha.to_string()))
            })
            .collect())
    }

    pub fn has_merges(&self, base: &str, tip: &str) -> Result<bool> {
        let out = self.run(&["rev-list", "--merges", &format!("{base}..{tip}")])?;
        Ok(!out.is_empty())
    }

    pub fn subject(&self, sha: &str) -> Result<String> {
        self.run(&["log", "-1", "--format=%s", sha])
    }

    pub fn is_clean(&self) -> Result<bool> {
        Ok(self.run(&["status", "--porcelain"])?.is_empty())
    }

    /// Clean apart from untracked files, which a reset would not touch anyway.
    pub fn is_clean_tracked(&self) -> Result<bool> {
        Ok(self.run(&["status", "--porcelain", "--untracked-files=no"])?.is_empty())
    }

    pub fn fetch(&self, remote: &str, refspecs: &[&str]) -> Result<()> {
        let mut args = vec!["fetch", "--quiet", "--prune", remote];
        args.extend_from_slice(refspecs);
        self.remote(&args)?;
        Ok(())
    }

    /// Point `refs/heads/<branch>` on `remote` at `sha`, but only if it is
    /// still where we last saw it (`expect`; `None` = must not exist). A bare
    /// `--force-with-lease` right after a fetch would compare against what the
    /// fetch just saw, guarding nothing.
    pub fn push_lease(&self, remote: &str, sha: &str, branch: &str, expect: Option<&str>) -> Result<()> {
        let lease = format!("--force-with-lease=refs/heads/{branch}:{}", expect.unwrap_or(""));
        self.remote(&["push", "--quiet", &lease, remote, &format!("{sha}:refs/heads/{branch}")])?;
        Ok(())
    }

    pub fn push_force(&self, remote: &str, sha: &str, branch: &str) -> Result<()> {
        self.remote(&["push", "--quiet", "--force", remote, &format!("{sha}:refs/heads/{branch}")])?;
        Ok(())
    }

    pub fn delete_remote_branch(&self, remote: &str, branch: &str) -> Result<()> {
        self.remote(&["push", "--quiet", remote, &format!(":refs/heads/{branch}")])?;
        Ok(())
    }

    /// Would merging `a` and `b` conflict? Answered without a worktree.
    pub fn merge_conflicts(&self, a: &str, b: &str) -> Result<Vec<String>> {
        let out = self.output(&["merge-tree", "--write-tree", "--name-only", "--no-messages", a, b])?;
        match out.status.code() {
            Some(0) => Ok(Vec::new()),
            Some(1) => Ok(String::from_utf8_lossy(&out.stdout)
                .lines()
                .skip(1)
                .take_while(|l| !l.is_empty())
                .map(str::to_string)
                .collect()),
            _ => Err(eyre!(
                "git merge-tree failed:\n{}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// The tree `base..tip` would make replayed onto `onto`, or `None` if
    /// it conflicts. Answered without a worktree.
    pub fn replay_tree(&self, base: &str, tip: &str, onto: &str) -> Result<Option<String>> {
        let merge_base = format!("--merge-base={base}");
        let out = self.output(&["merge-tree", "--write-tree", "--no-messages", &merge_base, onto, tip])?;
        match out.status.code() {
            Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string())),
            Some(1) => Ok(None),
            _ => Err(eyre!(
                "git merge-tree failed:\n{}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    pub fn checkout_detached(&self, rev: &str) -> Result<()> {
        self.run(&["checkout", "--quiet", "--detach", rev])?;
        Ok(())
    }

    pub fn head(&self) -> Result<String> {
        self.sha("HEAD")
    }

    pub fn cherry_pick(&self, sha: &str) -> Result<Step> {
        // Kept even when empty so the pick never stops on one; the caller
        // decides what an empty result means.
        self.step(&["cherry-pick", "--allow-empty", "--keep-redundant-commits", sha])
    }

    pub fn tree(&self, rev: &str) -> Result<String> {
        self.run(&["rev-parse", &format!("{rev}^{{tree}}")])
    }

    /// The merge or cherry-pick in progress, by what it brings together:
    /// the trees of its two sides and of their base. Commit shas won't do,
    /// as a pass makes the commits it builds on afresh, with new dates;
    /// the same trees meet the same way every time.
    pub fn conflict_key(&self) -> Result<String> {
        const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let other = |r: &str| self.rev_parse(r).ok().flatten();
        let (kind, other, bases) = if let Some(o) = other("CHERRY_PICK_HEAD") {
            let parent = self.rev_parse(&format!("{o}^")).ok().flatten();
            ("pick", o, parent.into_iter().collect::<Vec<_>>())
        } else if let Some(o) = other("MERGE_HEAD") {
            let bases = self.run(&["merge-base", "--all", "HEAD", &o]).unwrap_or_default();
            ("merge", o, bases.lines().map(str::to_string).collect())
        } else {
            return Err(eyre!("no merge or cherry-pick in progress in {}", self.dir.display()));
        };
        let mut bases = bases.iter().map(|b| self.tree(b)).collect::<Result<Vec<_>>>()?;
        if bases.is_empty() {
            bases.push(EMPTY_TREE.to_string());
        }
        Ok(format!("{kind}:{}:{}:{}", self.tree("HEAD")?, self.tree(&other)?, bases.join(",")))
    }

    /// Whether `rev` changes nothing: its tree is its parent's.
    pub fn is_empty_commit(&self, rev: &str) -> Result<bool> {
        let tree = |r: String| self.run(&["rev-parse", &format!("{r}^{{tree}}")]);
        Ok(tree(rev.to_string())? == tree(format!("{rev}^"))?)
    }

    pub fn merge(&self, rev: &str, message: &str) -> Result<Step> {
        self.step(&["merge", "--no-ff", "-m", message, rev])
    }

    fn step(&self, args: &[&str]) -> Result<Step> {
        let out = self.output(args)?;
        if out.status.success() {
            return Ok(Step::Clean);
        }
        let unmerged = self.unmerged()?;
        if unmerged.is_empty() {
            return Err(eyre!(
                "git {} failed in {}:\n{}",
                args.join(" "),
                self.dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(Step::Conflict(unmerged))
    }

    /// Each file left conflicted by the step in progress, with what each
    /// side has of it.
    pub fn conflict_sides(&self) -> Result<Vec<crate::mend::Sides>> {
        self.sides(&["ls-files", "--unmerged", "-z"])
    }

    fn sides(&self, list: &[&str]) -> Result<Vec<crate::mend::Sides>> {
        use crate::mend::{Side, Sides};
        let mut sides: Vec<Sides> = Vec::new();
        for entry in self.run_raw(list)?.split('\0').filter(|e| !e.is_empty()) {
            let (meta, path) = entry.split_once('\t').ok_or_else(|| eyre!("git ls-files -u: {entry}"))?;
            let mut meta = meta.split(' ');
            let (mode, blob, stage) = (meta.next(), meta.next(), meta.next());
            let (Some(mode), Some(blob), Some(stage)) = (mode, blob, stage) else {
                return Err(eyre!("git ls-files -u: {entry}"));
            };
            if sides.last().is_none_or(|s| s.path != path) {
                sides.push(Sides {
                    path: path.to_string(),
                    base: None,
                    ours: None,
                    theirs: None,
                });
            }
            let here = sides.last_mut().unwrap();
            let side = Some(Side {
                mode: mode.to_string(),
                blob: blob.to_string(),
            });
            match stage {
                "1" => here.base = side,
                "2" => here.ours = side,
                _ => here.theirs = side,
            }
        }
        Ok(sides)
    }

    /// The tree the step in progress would commit with each conflicted
    /// `path` settled as `blob` with `mode`, or as gone. Worked out in an
    /// index of its own: the step in progress is not touched.
    pub fn tree_settled(&self, settled: &[(&str, &str, Option<&str>)]) -> Result<String> {
        let git_dir = PathBuf::from(self.run(&["rev-parse", "--absolute-git-dir"])?);
        let scratch = tempfile::NamedTempFile::new_in(&git_dir)?;
        std::fs::copy(git_dir.join("index"), scratch.path())?;
        let run = |args: &[&str]| -> Result<String> {
            let out = self.command().env("GIT_INDEX_FILE", scratch.path()).args(args).output()?;
            self.finish(args, out)
        };
        for (path, mode, blob) in settled {
            match blob {
                Some(blob) => run(&["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")])?,
                None => run(&["update-index", "--force-remove", "--", path])?,
            };
        }
        run(&["write-tree"])
    }

    /// Settle a conflicted `path`, a regular file, as `blob` with `mode`,
    /// or as gone: the same index entry `tree_settled` makes.
    pub fn stage_blob(&self, path: &str, mode: &str, blob: Option<&str>) -> Result<()> {
        match blob {
            Some(blob) => {
                self.run(&["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")])?;
                self.run(&["checkout-index", "--force", "--", path])?;
            }
            None => {
                self.run(&["rm", "--quiet", "--force", "--", path])?;
            }
        }
        Ok(())
    }

    /// Put back the conflicts in `paths` as the step in progress left
    /// them. Only for files both sides have: git can't rebuild the others.
    pub fn unresolve(&self, paths: &[String]) -> Result<()> {
        for path in paths {
            self.run(&["update-index", "--unresolve", "--", path])?;
            self.run(&["checkout", "--merge", "--", path])?;
        }
        Ok(())
    }

    /// Drop changes to tracked files that aren't staged, and untracked
    /// files, leaving conflicted files as they are.
    pub fn discard_unstaged(&self) -> Result<()> {
        // A conflicted path is listed as changed too.
        let unmerged = self.unmerged()?;
        let changed = self.run_raw(&["diff", "--name-only", "-z"])?;
        for path in changed.split('\0').filter(|p| !p.is_empty() && !unmerged.iter().any(|u| u == p)) {
            self.run(&["checkout", "--", path])?;
        }
        self.run(&["clean", "--quiet", "-fd"])?;
        Ok(())
    }

    pub fn has_object(&self, sha: &str) -> bool {
        self.succeeds(&["cat-file", "-e", sha]).unwrap_or(false)
    }

    pub fn blob(&self, sha: &str) -> Result<Vec<u8>> {
        let out = self.output(&["cat-file", "blob", sha])?;
        if !out.status.success() {
            return Err(eyre!("no blob {sha} in {}", self.dir.display()));
        }
        Ok(out.stdout)
    }

    pub fn write_blob(&self, file: &Path) -> Result<String> {
        self.run(&["hash-object", "-w", "--", &file.to_string_lossy()])
    }

    pub fn unmerged(&self) -> Result<Vec<String>> {
        let out = self.run_raw(&["diff", "--name-only", "--diff-filter=U", "-z"])?;
        Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
    }

    /// Is the conflict in progress fully and plausibly resolved: nothing
    /// unmerged, no conflict markers left in what is staged.
    pub fn resolution_problems(&self) -> Result<Option<String>> {
        let unmerged = self.unmerged()?;
        if !unmerged.is_empty() {
            return Ok(Some(format!("still unmerged: {}", unmerged.join(", "))));
        }
        self.run(&["add", "--update"])?;
        // --check also flags whitespace, but over everything the operation
        // brings in; that is the sets' own, not the resolution's.
        let out = self.output(&["diff", "--cached", "--check"])?;
        let markers: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.ends_with(": leftover conflict marker"))
            .map(str::to_string)
            .collect();
        if !markers.is_empty() {
            return Ok(Some(format!("conflict markers left:\n{}", markers.join("\n"))));
        }
        Ok(None)
    }

    /// Finish the cherry-pick or merge whose conflict was just resolved.
    pub fn conclude(&self) -> Result<()> {
        match self.in_progress()? {
            Some(InProgress::CherryPick) => {
                // `cherry-pick --continue` refuses a pick the resolution left
                // empty, whatever the pick was started with; as in
                // `cherry_pick`, the caller decides what empty means.
                self.run(&["commit", "--allow-empty", "--no-edit"])?;
            }
            Some(InProgress::Merge) => {
                self.run(&["commit", "--no-edit"])?;
            }
            Some(InProgress::Rebase) => {
                self.run(&["rebase", "--continue"])?;
            }
            None => return Err(eyre!("nothing in progress to conclude in {}", self.dir.display())),
        }
        Ok(())
    }

    pub fn in_progress(&self) -> Result<Option<InProgress>> {
        let git_dir = PathBuf::from(self.run(&["rev-parse", "--absolute-git-dir"])?);
        Ok(if git_dir.join("CHERRY_PICK_HEAD").exists() {
            Some(InProgress::CherryPick)
        } else if git_dir.join("MERGE_HEAD").exists() {
            Some(InProgress::Merge)
        } else if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
            Some(InProgress::Rebase)
        } else {
            None
        })
    }

    pub fn abort_in_progress(&self) -> Result<()> {
        match self.in_progress()? {
            Some(InProgress::CherryPick) => self.run(&["cherry-pick", "--abort"])?,
            Some(InProgress::Merge) => self.run(&["merge", "--abort"])?,
            Some(InProgress::Rebase) => self.run(&["rebase", "--abort"])?,
            None => return Ok(()),
        };
        Ok(())
    }

    pub fn reset_hard(&self, rev: &str) -> Result<()> {
        self.run(&["reset", "--quiet", "--hard", rev])?;
        Ok(())
    }

    pub fn remerge_diff(&self, merge: &str) -> Result<String> {
        self.run(&["show", "--remerge-diff", "--format=%H %s", merge])
    }

    pub fn changed_files(&self, merge: &str) -> Result<Vec<String>> {
        let out = self.run(&["show", "--remerge-diff", "--name-only", "--format=", merge])?;
        Ok(out.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProgress {
    CherryPick,
    Merge,
    Rebase,
}
