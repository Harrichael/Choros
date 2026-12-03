# Landing queue

Choros tracks a change from "done in my workspace" to "merged on main". You
*land* a workspace's work into a named **queue**. The queue keeps a private
graph of **landing-sets** (one landing-set = one future PR) and a **merge head**
(main plus everything queued) that new work starts from. Only landing-sets
whose dependencies have all merged — the **front** — go to GitHub, as draft
PRs. You press merge; `chorosd` notices, re-syncs everything behind it,
rebuilds the merge head and opens the next PRs.

The shape in one line: **everything behind the front is private, so the engine
may rewrite it freely; everything at the front is public, so the engine only
ever adds to it.** Most rules below fall out of that. One corollary: a set's
place in the graph is settled before its PR opens; a public set is never moved
behind another one unless it is unpublished (`choros landing deps --unpublish`),
which closes its PR and makes it private again.

Without a queue, a repo in a workspace is in **instant mode**: landing merges
to main straight away. With `via = "pr"`, a PR that can't merge at once
(a review due, checks running) waits; when it merges, `chorosd` logs it to
`instant.jsonl` without another land, even from an archived workspace, and
the workspace's next land settles its own record.

## Vocabulary

| Term | Meaning |
| --- | --- |
| Queue | A named landing pipeline for a trunk, branch-space or workspace, across every repo landed into it. Owns one dependency graph; per repo, a merge head, a sync clone and a resync agent session. |
| Landing-set | One landed batch of commits from one repo. Maps 1:1 to a PR. Branch `<queue>/landing-N` on that repo's origin; N is unique across the queue. |
| Dependency | Within a queue, in the same repo: A's commits sit on top of B's (B is part of A's base). In another repo, or in another queue: ordering only — A's PR does not open until B merges. |
| Front | Every queued, unparked landing-set whose dependencies have all merged. Several at once is normal. |
| Merge head | Per repo: `main` merged with every queued, unparked landing-set in that repo: what new work starts from. Branch `<queue>/merge-head` in the sync clone, and on that repo's origin once something has been queued there. |
| Landing | The folder `<trunk>/.choros-config/queues/<queue>/landing/landing-N/`: a small choros workspace on the landing branch, with a fork of the Claude session(s) that did the work. |
| Sync clone | `<trunk>/.choros-config/queues/<queue>/_sync/<repo>/`: a clone owned by Choros where every engine-side rebase, merge-head build and agent run happens. User workspaces are never rewritten by the daemon. |
| Resync agent | A headless Claude Code session per queue and repo, run in the sync clone, that resolves conflicts when you ask it to. |

## Configuration and scope

A queue is defined at the **trunk** and scoped to the whole trunk (any
workspace may join it), to **one branch-space** (workspaces in it and below
it), or to **one workspace**. It takes every repo: a repo's sync clone and
merge head appear when something first lands in it (or a diffbase PR names
it). A branch-space or workspace has at most one queue scoped to it.
All definitions live in one place, at the trunk, so the daemon has one thing to
scan and branch-spaces can come and go without moving queue state. A queue
scoped to a workspace or branch-space is archived by the daemon once that
folder has been archived and no set is open (to
`<trunk>/.choros-config/archive/landing/<queue>/_queue`).

```
<trunk>/.choros-config/queues/<queue>/
    queue.toml      # settings (hand-editable)
    queue.db        # graph + bookkeeping (engine-owned SQLite; a queue that kept these in state.json is moved over the next time it is locked)
    lock            # flock target; holds who has it (pid, command, since) while they do
    fetch-<repo>.lock    # one fetch of origin at a time, outside the queue lock
    fetched-<repo>.json  # what origin/* was as the last such fetch began
```

A command kept waiting for the lock names its holder and for how long, and
`choros status` shows a held lock, and a queue no pass has reached for ten
minutes, under the queue's name.

`queue.toml`:

```toml
scope = "trunk"                     # or { branch = "epic-x" } or { workspace = "epic-x/login" } (paths below the trunk; "root" is read as "trunk")
diffbase = ["Ordo#41", "Lib#12"]    # PRs to build on before they merge (see Diffbase)
[push]
merge_head = true                   # force-push <queue>/merge-head; false keeps it in the sync clone only
private_sets = true                 # push queued (not yet front) landing branches
[pr]
draft = true                        # open front PRs as drafts
[agent.resolver]                    # the resync agent; each agent has its own table
rotate_after = 10                   # resync-agent runs before its session is rotated
model = "opus"                      # always passed to claude, never its default
auto_resolve = true                 # the daemon hands conflicts to the agent (see Conflicts)
timeout_minutes = 20                # a run past this is stopped
daily_runs = 20                     # the daemon's agent runs per day (UTC)
user_claude_md = true               # false: the agent skips your ~/.claude CLAUDE.md and settings.json
[stack]
enabled = false                     # open PRs behind the front as GitHub stacked PRs (see Stacked PRs)
max_open = 5                        # stacking stops once a repo has this many open PRs in the queue
[merge]
structural = true                   # merge a conflicted file by its syntax tree, with Mergiraf if installed
[[merge.rule]]                      # the first rule a file matches is the one it gets (see Conflicts)
files = "CHANGELOG.md"              # a glob; with no `/` it names a file wherever it is
union = true                        # keep both sides' lines
[[merge.rule]]
files = "pnpm-lock.yaml"
regenerate = "pnpm install --lockfile-only"   # the file is made from the rest of the tree: make it again
```

Each repo lands on its origin's default branch. Queues made when a queue held
one repo still have `repo` and `main` lines; they say which repo the old sets
are in.

Pushing private branches runs any `on: push` CI on every re-sync; `choros
queue new` warns when a registry repo has such workflows. Merge method,
"delete head branch on merge" and "require branches to be up to date" are read
from GitHub's repo settings, never configured here.

Queue names must not equal an existing branch on a repo's origin (a branch
`ordo` and refs `ordo/landing-1` cannot coexist; checked when the repo first
lands) and must not be `landing` or `none`.

**Which queue a repo lands into.** In order: the queue the workspace bound it
to (`choros repo bind REPO QUEUE|none`, or the `choros work -i` picker); else the
queue scoped to the workspace, or to the nearest branch-space holding it; else
none, which is instant mode. So a queue scoped to a branch-space takes its
workspaces with no binding at all; binding is for trunk queues, and for
opting a repo out. Bindings live in the workspace's `.choros-landing.toml`,
alongside per-repo landing bookkeeping:

```toml
[repo.Ordo]
queue = "ordo"            # or "none"; absent: the scoped queue, if any
landed_through = "<sha>"  # everything up to here has been landed
```

A new workspace binds each repo to the queue it would land into (its
branch-space's default from `choros branch bind`, else the scoped queue), so
it is cloned **from that queue's merge head** (fetched from the sync clone
when the merge head is not pushed), with `landed_through = <merge head>`.
`choros queue new NAME [--workspace WS | --branch PATH]` creates a queue with
the default settings; with `-i` it asks for each one instead (NAME becomes
optional and, when given, the default). `choros queue ls [--all]` lists them.
Existing workspaces have no `landed_through`; it is taken as `merge-base HEAD
origin/main` the first time.

Instant mode settings: workspace meta, falling back to
`<trunk>/.choros-config/instant.toml`:

```toml
[instant]
via = "push"          # or "pr": open a PR and merge it at once (keeps a PR record, runs required checks)
```

## Landing

```
choros land continue [--deps SET,...|none|HEAD | -i] [--force] [--title T] [--body-file F] [--label L]... [--priority pN] [--session UUID]...
choros land archive  [--deps SET,...|none|HEAD | -i] [--force] [--title T] [--body-file F] [--label L]... [--priority pN] [--session UUID]...
```

**Scope.** Inside a repo: that repo. At the workspace root: every repo with
unlanded commits, each as its own landing-set with its own number. Repos
landed together are not linked; a dependency across repos is added by hand
(`--deps` or `-i`, `choros landing deps`, or the queue TUI). A new set depends on the queued sets
of its own repo its commits need (*Plain land*). Multiple queues are locked
one at a time in name order.

**What is landed.** `rev-list --reverse landed_through..HEAD`, after the sync
below. Refused if `landed_through` is not an ancestor of `HEAD` (landed
commits were rewritten), if the tree is dirty, or if the range contains merge
commits.

### The check

Every land into a queue runs the repo's `check` on the new set's tip — its
dependencies plus its commits — whichever kind of land it is. A failing
check refuses the land and keeps the output in
`<trunk>/.choros-config/queues/<queue>/check-<repo>.log`; `--force` skips the
check. A queued repo needs one, set in `<trunk>/.choros-config/repos.toml`;
without it a land is refused before anything lands, short of `--force`:

```toml
[app]
check = "cargo check --workspace"
```

The check runs with the queue let go, so a slow one holds up no one else's
land. It runs in `queues/<queue>/_check/<repo>`, a worktree of the sync
clone kept at one path so build output carries over, under a lock of its
own. After it the land takes the queue again and rebuilds the tip; if the
queue moved meanwhile, the new tip is checked in turn. Verdicts are kept by
tree, so a tip rebuilt the same isn't checked twice.

Only the set's own tip is checked, not the merge head: sets that pass alone
and break together are left for CI to catch, in merge order.

### Head land (`--deps HEAD`: on the merge head)

1. **Sync the workspace first**, in place: if the queue's merge head has moved
   past `base`, rebase `landed_through..HEAD` onto it (this is `choros repo sync`).
   Conflicts stop the land with a message naming the files; the calling
   session (the one that wrote the code) resolves them and runs `land` again.
   This is where land-time conflicts belong.
2. Take the queue lock. If the merge head moved again meanwhile, release and
   repeat step 1.
3. The landing-set's deps are every queued, unparked set in the queue; its
   base is the merge head; its tip is `HEAD`. No replay is needed: the
   workspace already sits on the base.
4. Check `HEAD` (*The check*); a check that ran with the queue let go
   starts again from step 1.
5. Push `<queue>/landing-N` (if `push.private_sets` or the set is at the
   front), record the set, rebuild the merge head (now a fast-forward to the
   new tip), set `base = landed_through = HEAD`.

### Fork land

A land with `--deps` (`none` = based on main), or `-i` for a picker of
queued sets (and other queues' sets, as ordering-only edges), forks: it lands beside the queue, on only those sets. The workspace's own unmerged earlier sets are always added as deps, so
a fork never loses commits it builds on.

1. Base: no deps → `origin/main`; one dep → its tip; several → a private base
   commit merging their tips.
2. In the sync clone (which first fetches the workspace repo:
   `fetch <workspace path> +<ws branch>:refs/choros/incoming/<ws>`),
   cherry-pick the landed commits onto the base. Conflicts → *Conflicts*.
   A clean cherry-pick that changes less than the commits did (they remove
   lines a set left out of `--deps` added) refuses the land, naming the set.
3. **Test-merge into the merge head before anything is public.** A set the
   fork clashes with was left out of `--deps`, but the two can't both be at
   the front (*Plain land*, step 3): the fork goes behind it too, and the
   replay runs again on top of it.
4. Check the tip (*The check*): a failure refuses the land, naming no sets to
   add: beyond a set it clashes with, they were picked.
5. Push, record, rebuild the merge head. `landed_through = HEAD`; `base` is
   unchanged (the workspace still sits on the merge head).

### Plain land (no `--deps`: on what the commits need)

A plain land lands on as little of the queue as the commits need:

1. Start on main plus the workspace's own earlier sets.
2. Replay the commits there. A conflict adds the queued sets that changed the
   conflicting files, and the replay runs again. So does a replay that goes
   through but changes less than the commits did: removing lines a skipped
   set added is "already done" without it, and that part would be lost. The
   skipped sets that changed those files are added.
3. Test-merge the result against every other leaf. A set it clashes with
   side by side isn't needed, but the two can't both be at the front:
   whichever merged second would conflict on GitHub, and the push that
   fixes it costs that PR its approvals. So the land goes behind it, and
   the replay runs again on top of it. The set records that only the lines
   put it there (`lines_only`): it doesn't build on that set, and either
   could have gone first. That replay conflicts where the lines meet, and
   is settled as any conflict needing no judgment is (*Conflicts*); one
   that does need it falls back to everything queued, where the workspace
   is moved onto the merge head for whoever wrote the commits to settle.
   (A clash a set under these commits already has, beside the same set, is
   that pair's to settle and isn't taken up again.)
4. Check the result. Not conflicting isn't the same as not needing: the
   commits may call what a skipped set adds. If the check fails, search for
   what it needs. Each probe adds a whole line of skipped work — a set with
   what it builds on, since a set can't land without its base. Each line is
   tried alone, newest first; more sets are taken to only help a check pass,
   so along the first line that passes, halving finds the shortest prefix
   that still passes, which ends at the set the commits were missing. The
   land goes on that set's line.

The land reports each dependency and why, and the sets it went ahead of.
When nothing short of the whole queue works — its commits need every set,
the sets they need conflict with each other, they conflict with main itself,
or no line passes the check alone — it lands on the merge head as a head
land does, checked there too, and warns why unless the commits simply need
every set.

### Every kind, after recording

- **Sessions** (see *Landings and sessions*) are forked into the new landing
  folder right away.
- If the set is already at the front (a no-dep fork, or a queue with nothing
  else queued), open its PR now.
- `archive`: archive the workspace once every repo in scope has landed; refuse
  if another repo in the workspace still has unlanded commits outside the
  scope. The shell function `cd`s to the nearest space still there, as for `choros archive`.
  Run by an agent session, the workspace is marked instead and the daemon
  archives it once that session's process is gone, unless commits were made
  since and not landed.
  `continue`: keep the workspace and its session for the next change.

**PR text.** The land-the-plane skill passes `--title` and `--body-file` with
the text it proposes at land time; it is stored with the set. A raw-terminal
land stores none: the body is blank and the title falls back to the set's
first commit subject (GitHub requires one).

**Priority.** `--priority p0` (most urgent) to `p4` is kept on each set made;
a set without one gives way to any with one. It orders sets that meet only
in their lines (`lines_only`), where either could go first. A plain land
goes ahead of a less urgent set it clashes with, instead of behind it, when
neither that set nor anything on it has a PR and it replays whole on top
of the new set; the set is then put behind the new one, and the next pass
moves it there. A set with a PR is public and keeps its place. The priority
is fixed at the land.

**Labels.** Each `--label` is kept, in order and without repeats, on every
set the land makes, and shown by `choros status`. Choros never reads them;
they are for other tools to tie their own records to a set, and a trunk's
context hook can look them up for whoever resolves a conflict (*Conflicts*). Instant mode
makes no set, so it keeps them on the land's line in its log (below).

**Instant mode.** Fetch, rebase `landed_through..HEAD` onto `origin/main` in
the workspace (conflicts stop the land as in a head land), then push to main
or open a PR and merge it with the first method the repo allows. No landing
folder. The land isn't done until the PR merges: one that can't merge yet (a
review due, checks running) is recorded in the workspace, and the next land
finishes it first, retrying it while open, counting it once merged, and
forgetting it if closed, which leaves its commits to land again. A second PR
with the same commits is never opened. Each land, once on main, appends a
line to `<trunk>/.choros-config/instant.jsonl` with its repo, workspace, last
commit, PR, labels and sessions: the only record of it other tools can read.

### The land hook

A workspace can name a command that every land from it runs, so that
whatever tracks the work it is for can follow along. Choros still gives
labels no meaning: the hook does.

```
choros hook land "tracker land-hook --task 12"   # in the workspace; `none` drops it
```

It is run as `tracker land-hook --task 12 before`, then `… after`.

**Before** anything lands, it reads the land as JSON on stdin: `mode`
(`continue` or `archive`), `labels`, `priority` (`p0`…`p4` or null), `title`,
`body`, `session` (the Claude Code session, or null) and `workspace`. It may
print a JSON object with any of `labels`, `priority`, `title` and `body`, and
the land goes ahead with those instead; printing nothing changes nothing. If
it fails, nothing lands, and what it wrote to stderr says why. A body it
gives counts as given, so a hook that wants a session to write its own PR
body leaves `body` out when there was none.

**After** the sets are made, and before an `archive` moves the workspace, it
reads the same JSON as the land went ahead with, plus `landed`: each set's
`repo`, `queue` and `n` (the last two null for a land straight to main). The
land stands whatever it does; a failure is shown as a warning.

It runs where `land` was run, with its stderr on the terminal. A workspace
with no hook lands as it always did, and a set's landing folder never has
one.

## Diffbase

A queue normally builds on main. Its diffbase lists PRs it builds on before
they reach main, as `repo#N`: any PRs, landed through Choros or not. (A queue
made when queues held one repo also reads `#N` as its repo.) `choros queue base add|rm NAME REF…` (`app#40,41 lib#7`: a bare number is in the repo before it; all or none) edits the list in
`queue.toml` (only that line, under the queue's lock) after checking the PR is
open and its repo is in the registry; `choros queue base NAME` and `choros
status` show it.

- **Built on.** In each repo, its open listed PRs are merged onto main, one at
  a time in list order, into that repo's *diffbase*. It replaces main as the
  start of every set's base in that repo, of its merge head, and so of every
  workspace synced onto it. It is rebuilt only when its inputs change (a PR's
  head moves, one merges, or a set of the queue merges); otherwise it keeps
  the main it was built on, as a set's base does.
- **Nothing opens early.** Front sets open their PRs only once every listed PR
  has merged (asked of GitHub, since a squash merge leaves no trace in git) and
  the set has been replayed onto plain main.
- **Closed PRs are left out.** A listed PR closed without merging is built
  without, as if taken off the list, until it is reopened: its code leaves the
  diffbase, the merge head and new workspaces, sets are replayed off it (one
  that needed it parks like any conflict), and nothing waits for it. It stays
  in `queue.toml`, and `choros status` shows it as left out.
- **Parks.** A listed PR that won't merge onto main and those before it parks
  the whole queue, naming the pair and the files. Nothing else moves while the
  diffbase is parked. `choros queue resolve` resolves the conflict like any
  other: it is recorded, and used again on each rebuild that meets the same
  files as they were. That resolution exists only to hold the queue together
  and never ships: when the PRs merge, main's own resolution is what the sets
  are replayed onto.
- **Changes take effect at once.** `queue base add` and `queue base rm` run a
  pass before they return, so the diffbase and merge head are rebuilt right
  away (and a conflict shows, at a terminal resolvable, at once). A hand edit
  of `queue.toml` is read on the daemon's next pass. Workspaces already open
  stay where they are until `choros repo sync`, which their prompt asks for
  with `⇣sync`; new ones start on the new merge head.

## Merge head

Rebuilt from scratch on every land, re-sync and graph edit, in the sync clone:

1. Start at `origin/main`, or the diffbase when there is one.
2. Take the queue's queued, unparked sets that no other such set depends on
   (the leaves); each contains its own ancestors.
3. One leaf: the merge head is that leaf's tip. Several: merge them in
   ascending landing number with `git merge --no-ff`.
4. Force-push `<queue>/merge-head` if `push.merge_head`, unless nothing has
   ever been queued in that repo: its merge head is then just main, and the
   repo may be one you can only read.

Merge commits made here belong to the merge head only. Their SHAs are kept in
`queue.db` as *recorded resolutions*.

A workspace needs a sync (`⇣sync` in the prompt) when the merge head's
*content* moved past its `base` — compared as (main SHA, set of `(set, tip)`
pairs it contains), not by merge-head SHA, which changes on every rebuild.
`queue.db` stores the current composition; the workspace meta stores the one
its `base` had.

## The daemon

`chorosd` is a launchd agent (installed by dev-setup, like Ordo). It finds
trunks in `~/.config/choros/trunks.toml` (written by `choros init`; the older
`roots.toml` is still read). Every 2
minutes, or when `choros queue sync` pokes it (with no daemon running,
`choros queue sync` runs the same pass in-process), for each queue, on a
thread of its own, it **try-locks** (skips a queue whose lock is held) and
runs one pass. Commands wait for the lock while the
daemon only tries it, so a queue busy with one command after another would
never get a pass of the daemon's own: after three passes in a row find it
locked, the daemon waits for the lock instead, and says so in its log.
Its own thread keeps that wait from holding up any other queue.

Each pass is **level-triggered**: it computes what every set should look
like from the graph, origin and GitHub, and fixes any difference. A crash mid-pass heals on
the next pass. Every fetch, push, `ls-remote` and `gh` call is stopped after
5 minutes (a clone after 30) and fails as any error would (a fetch ends the
pass; a push fails only its set): a connection that dies mid-call would
otherwise hang the pass, and every land behind its lock, for hours.

0. **Recover.** If the sync clone has a rebase, cherry-pick or merge in
   progress, abort it and `reset --hard`. Complete or roll back the journalled
   operation in `queue.db`.
1. **Observe.** Take the fetch made before the lock (see *Fetching with
   the queue let go*). For each open PR: merged → mark merged, keep its final
   tip; closed unmerged → park the set *and its whole subtree* (out of the
   merge head) awaiting a decision; reopened → unpark.
2. **External pushes.** If a set's remote tip has moved past its recorded tip
   (review fixes pushed from its landing, at the front or not), adopt the new
   commits as part of the set. A pushed merge that brings in the main a
   set was parked clashing with resolves that park.
3. **Desired base** of each queued private set:
   - all deps merged → `origin/main`;
   - some deps merged → a merge of `origin/main` with the unmerged deps'
     tips (a single unmerged dep whose tip already contains `origin/main`
     is used directly);
   - none merged → the deps' tips (merged together when several).

   If the desired base differs from the recorded one, replay the set's own
   commits (`recorded base..tip`, no merges) onto it by cherry-pick, and push
   with `--force-with-lease=<ref>:<recorded tip>`. Squash merges need nothing
   special: the set's own commits are known exactly. A commit that comes out
   empty on the new base is dropped: its change already reached main some
   other way, and its PR would otherwise list it, and GitHub's squash message
   carry its text, for a change the diff doesn't have.
4. **Public sets** are never rebased. They are left alone unless they conflict
   with main or the repo requires branches to be up to date; then `origin/main`
   is *merged into* them (a new commit; review comments stay put).
5. Rebuild the merge head.
6. Open draft PRs for sets that just reached the front (all deps merged,
   cross-queue deps included). A set left with no commits of its own has
   nothing to review: it is marked merged without a PR, and goes the way of
   any merged set.
7. **Landing folders** of private sets that were re-synced are `reset --hard`
   to the new tip when clean; when dirty, status warns. Merged sets' landing
   folders move to `archive/landing/<queue>/landing-N` (from `continue` and
   `archive` alike).

Any conflict parks **only the affected set and its subtree**; the rest of the
queue keeps moving, and new lands are accepted (a land that would depend on a
parked set excludes it, like the merge head does). Operations are journalled in
`queue.db` before pushing and committed after. Locks are held only for short
steps, never while waiting on a person.

**Source of truth:** GitHub/origin for PR state and public branch tips;
`queue.db` for the graph, bases and the expected tips of private branches. A
failed lease on a private branch means an external push (step 2), not
corruption. `choros queue doctor` reconciles the two by hand.

**Origin holds a copy.** The graph, each set's change, where it sits and
what settled it are in `queue.db`, and the commits are in the sync clone.
What origin has comes in only as a difference from that record, looked at
before it is taken: commits added to a set's branch join the set, GitHub's
rebase of a stack is taken as a move, and a rewrite is not taken without
asking. A rewritten branch parks its set (`diverged`) for you to say which
stands: `choros queue resolve` takes origin's as a change to the set,
`choros queue restore NAME N` puts the queue's back. A branch deleted there
is pushed again when the set next moves, or at once by `queue restore`; if
GitHub closed its PR with it, reopen the PR after. Two limits: junk pushed
on top of a branch looks like an addition and is taken as one (the earlier
tips stay held in the sync clone, under `refs/choros/kept/`), and what only
origin knows still comes from it: whether a PR merged, its reviews, and
what main is.

**A set's change and where it sits are kept apart.** The change is the set's
own commits as someone last left them: by the land, as they were written in
the workspace, or by a push to its branch, whoever made it (commits added are taken as part of the set; a
rewrite parks it until accepted). Where it sits is what the queue's replays
make of that change on its current base. `queue.db` keeps each change a set
has had since this was first kept, and each place the queue settled it; the
sync clone holds a ref (`refs/choros/kept/<n>/<sha>`) to each while the set
is open, so git's cleanup there leaves them be. (A sync clone borrows
objects from the registry clone, whose own cleanup these refs do not reach.)
`choros landing log N` lists them.

`gh` runs with the trunk's account (`GH_CONFIG_DIR=<trunk>/.choros-config/gh`
when present). The daemon runs Claude only as the resync agent, for the
conflicts it settles on its own (*Conflicts*).

Branch cleanup: GitHub deletes merged PR branches itself when the repo setting
is on. Choros deletes what GitHub never sees as merged: branches of dropped
sets and the merge head of a deleted queue.

## Conflicts

A conflict can arise in a fork land's replay, a daemon re-sync, a
multi-dependency base, the merge head, or merging main into a public set.

**A conflict that needs no judgment is settled first**, at a land and in the
daemon alike. Each conflicted file is tried from its three versions alone:

1. the way this queue settled those same three versions before, whoever
   first did (kept in `queue.db`, by whole file, so an answer is never used
   on a clash that only looks the same);
2. a `[[merge.rule]]` with `union`: both sides' lines are kept;
3. [Mergiraf](https://mergiraf.org), when it is installed and
   `merge.structural` is on: a merge of the file's syntax tree, which
   settles two changes that touch neighbouring lines and nothing in common.

A file with a `regenerate` rule is made again by its command, run in the
sync clone once every other file is settled. Only regular files are tried:
not symlinks, not submodules.

It is all or nothing. If every file has an answer and the result can be
trusted, the step goes on; otherwise the conflict goes, as git left it, to
the agent or to you. Trusted means the repo's check passes on the result
(run with the queue let go: see *Slow work* below; the set waits meanwhile).
The one thing taken without it is an answer this queue took before from a
`union` rule or from Mergiraf: those follow from the three versions alone,
and passed the check when first given. An answer the agent or a person
gave before, or a command made, is checked again: it was right for the
tree it was given in. So a repo with no check has nothing settled this way.

Whoever settles a file, `queue.db` records what did, and `choros landing
log N` lists it for the conflicts settled where landing-N now sits.

**The daemon resolves on its own** with the resync agent, unless the queue's
`agent.auto_resolve` is off. It trusts a fix only once the repo's check passes
on it; otherwise it parks, and keeps the fix and the check's output in
`<trunk>/.choros-config/queues/<queue>/auto-resolve-<repo>.log`. Limits: one
try per conflict, meaning the same operation on the same content (see *Slow
work* below; a conflict parked with no one to ask, or past the day's runs,
gets that try on a later pass; one already tried waits for its inputs to
change, or for `choros queue resolve`, which also forgets failed checks);
`agent.daily_runs` runs a day; `agent.timeout_minutes` a run. What it did
goes to the daemon's log.

**Slow work runs with the queue let go.** A pass holds the queue's lock, and
a repo's check or the resync agent can take most of an hour, which every
land, sync and pass of the queue would otherwise wait out. So a pass never
runs either. When a fix made without judgment needs its check, or the
daemon's agent may have its go, the pass parks the set as *waiting* (not
parked: no one needs to act), notes the job in `queue.db`, and goes on.
Whoever ran the pass then runs the job unlocked: the check in the `_check`
worktree, the agent in `<queue>/_resolve/<repo>`, a worktree of the sync
clone where the conflict is met again from the same two commits. What comes
of it is kept under the conflict's content (the trees of its two sides and
their base: a pass makes its commits afresh, with new dates, but the trees
stay the same): the whole tree that was checked, whether the check passed,
and who made it (the agent, or the merge rules as they stand, each with the
repo's check). The next pass, run straight after, meets the same conflict
and takes that very tree, so a `regenerate` command that never makes the
same bytes twice, or an agent that touched more than the conflicted files,
still settles. An answer whose inputs moved on is never met again, so
nothing has to confirm the queue stood still. The agent's one try is
counted by the same content. `choros queue
sync` runs the checks this way itself, and passes again; the agent's go is
the daemon's. A land runs the checks its own steps ask for, unlocked, and
tries the step again. Each go of the daemon's agent starts a fresh session,
as sessions are kept per folder; it is shown how the same files were
settled before. `choros queue resolve`, run by hand, still drives its agent
or you in the sync clone with the lock held.

**Fetching with the queue let go.** A fetch of origin can take most of a
minute, and a land takes the lock several times. So each step fetches
before it takes the lock, into `refs/choros/fetched/`, and once it holds the
lock moves that into `origin/*` ref by ref. The steps read only `origin/*`,
so nothing moves under them. A ref the queue itself pushed after the fetch
began is left alone: its push is newer than what the fetch saw. A command
fetches at its start, so a `choros queue sync` typed after a push sees it,
and its later steps reuse that fetch for 30 seconds; the queue's own
pushes reach `origin/*` as they are made, so a fetch only learns what
others did. A fetch another process began while this one waited for it
counts as its own. A pass that hears of a merge still fetches under the
lock, and so does a step that must confirm a push a crash left unconfirmed
while someone else is fetching.

What the daemon leaves parked, `choros status` shows, and `choros queue
resolve <queue>` asks about, every time:

- **a)** Trust the agent: it resolves, Choros checks, then pushes.
- **b)** The agent resolves, the diff is printed, then you choose push or
  intervene.
- **c)** Intervene: Claude Code opens interactively in the sync clone on the
  resync agent's current session, and you drive. It may do what the agent
  may (edit, stage), and is barred from what it is barred from.

Without a TTY (from inside a Claude session), `resolve` takes `--agent=trust`
or prints the parked operation and exits non-zero.

**Sets that clash side by side** never both sit at the front after a land:
it goes behind the set it clashes with (*Plain land*, *Fork land*). Two sets
at the front can still come to clash afterwards, by a commit pushed to one
of them. The newer is then parked out of the merge head until the pair is
resolved there, and the pair is noted on it (`conflicts_with`); once both
are public, the only other choice is closing one PR and re-queueing it as a
dependent. Sets landed beside a clash before that was ruled out carry the
same note. Work landed on top of one of a pair inherits the clash and does
not go behind the other for it: that is the pair's to settle.

**A set replayed after losing its footing starts from its change.** A set's
replay normally starts from where it sits, so what was settled to put it
there carries forward as the sets under it move on or merge. When a set it
sat on is no longer under it (dropped), that settling was made against work
that is gone, and the replay starts from the set's change as it was last
left (*Source of truth*).

**A closed PR** (parked with its subtree): reopen it; drop it (rebase its
dependents without it, conflicts parked as usual); or close the dependents
too.

**Reusing resolutions.** Every resolving merge commit is recorded. The agent
is handed `git show --remerge-diff <merge>` for any recorded resolution
touching the same files — exactly how it was fixed before. The sync clone does
not run git's `rerere`, and turns it off where an older Choros turned it on:
rerere keys an answer on the clashing lines alone, so it replays one set's
answer onto another set whose clash only looks the same, and staged unseen,
that dropped a set's work.

**What each side is for.** Whoever resolves — the agent, or you driving it —
is told about every queued set whose changes meet in the conflicted files: its
PR title and body, its commit subjects, and, for each of its labels, what the
trunk's context hook prints. Choros never reads a label itself; the hook does:

```toml
# <trunk>/.choros-config/context.toml
label = "ergon show {} --intent"    # {} is the label, passed as an argument
```

A label the hook fails on, or prints nothing for, is left out.

**Checks after any resolution**: no unmerged paths, no
conflict markers (`git diff --check`, ignoring its whitespace warnings: they
cover all the sets bring, not just the resolution). A resolution that fails
them stays parked.

**The resync agent** runs from the daemon or from `choros queue resolve`, in
`<trunk>/.choros-config/queues/<queue>/_sync/<repo>/`, on the queue's `agent.model`:

```
claude -p --model <model> --resume <id> --permission-mode acceptEdits \
  --allowedTools 'Read,Edit,Write,Bash(git status*),Bash(git diff*),Bash(git add*),Bash(git log*),Bash(git show*),Bash(git cherry-pick --continue*),Bash(git rebase --continue*),Bash(git merge --continue*)' \
  --disallowedTools 'Bash(git push*)' --output-format json "<canned prompt>"
```

Choros mints the session id with `--session-id` on first use, records it in
`queue.db`, and resumes it on later runs. A resume that fails (Claude Code
has refused to resume a session it made) is retried at once in a fresh
session, which is recorded in its place. After `agent.rotate_after` runs it
starts a new session, seeded with a handoff summary; the queue's long-term
notes live in a `CLAUDE.md` in the sync clone. The canned prompt names the
operation, conflicted files, what each side is for, and any recorded
resolution.
Choros, not the agent, pushes. Git in the sync clone runs with
`core.hooksPath=/dev/null` and `commit.gpgSign=false`.

## Stacked PRs

With `stack.enabled`, review doesn't wait for the front. A queued set behind
the front gets its PR early, as a GitHub stacked PR: its base is the branch
of the set it sits on, and GitHub links the chain into a native stack. A
stacked PR is an ordinary PR (a draft only if `pr.draft` says so), so people
review it; what stops it merging early is GitHub's stack rule: merging a PR
merges every PR under it with it, bottom up, under main's branch rules.
Nothing merges out of order.

**A stack is one straight line in one repo.** GitHub allows nothing else. So
a set is *stackable* when:

- it is queued and not blocked (neither it nor anything it builds on is
  parked or closed), and not at the front;
- it sits on exactly one unmerged set, in the same repo and queue (merged
  ones are on main and don't count, nor does one that another of its
  dependencies builds on; an unmerged set in another repo or queue means it
  can't stack);
- that set has a PR (at the front, or stacked) and no stacked child yet;
- it is built on that set's tip alone: no main the set below lacks. A set
  written on a newer main (landed from the merge head after main moved) is
  replayed onto the set below's tip first, at the newest main that set
  has; otherwise its PR, diffed against that set's branch, would show the
  newer main as its own change. If its commits conflict there (`git
  merge-tree`, no agent), it keeps its base and stays private until the
  front;
- the queue's diffbase isn't holding PRs back (*Diffbase*: nothing opens
  early).

A second child of a set, a set on two others, and a set waiting on another
repo or queue stay private until they reach the front, as without stacks.

**The longest line goes first.** A candidate's *line* is the longest
straight run of open sets through it: the stack it would join, itself, and
the longest chain of sets that build on it, one after another, in its repo.
When a set has several stackable children, the one with the longest line
continues the stack, since that line is the critical path; a tie goes to the
lower landing number. Once a PR is in a stack it stays there, even when a
longer line grows elsewhere later: unlinking a PR under review isn't worth
it.

**The cap.** Front PRs always open, as without stacks. Stacked PRs open only
while the repo has fewer than `stack.max_open` open PRs in the queue, front
and stacked together. So with a cap of 5, seven front sets means seven PRs
and no stacks; two front sets leave room for three stacked. Free slots go
the same way: the candidate with the longest line first. Candidates are
worked out again after each PR opens, so a whole line can stack in one pass.

**Why one hasn't opened.** A set stacks only when it sits on exactly one
open set (a PR has one base branch), that set's PR is in a stack or on main
with no other stacked PR on it, the set is built on that set's tip (not on a
newer main the branch below lacks), and the cap allows. `choros status`
says, under a set, which of these holds it back, and `choros landing show`
says so for any queued set without a PR; `--json` gives it as `waiting`.
The pass and the explanation read the same rules (`opening.rs`).

**Opening one.** The pass opens a stacked PR like a front one (title, body,
`pr.draft`), with base `<queue>/landing-P` for the set P it sits on, then
links it: `gh stack link <stack> <its PR>` adds it to the top of the stack
P is in, or `gh stack link <P's PR> <its PR>` starts one. (Naming P's PR
alone would not do once the stack holds others: a link that leaves out a
member is refused.) GitHub is the source of truth for links, as for PR state:
each pass reads the repo's stacks (`GET repos/{owner}/{repo}/stacks`) and
links any stacked set's PR that isn't in one, so a pass that died between
opening and linking heals. Until then `choros status` shows the PR as
unlinked. An unlinked PR gets no help from GitHub after a merge (it is only
pointed at main, and only if the repo deletes merged branches), so when the
set under it merges, Choros replays it onto main at once and points its PR
at main itself. `gh stack` is the `github/gh-stack` extension; a queue with
`stack.enabled` whose `gh` lacks it opens no stacked PRs and says so in the
pass's errors. The extension can't read a token kept in the keychain under
`GH_CONFIG_DIR`, so Choros passes `GH_TOKEN` from `gh auth token`.

**Which PRs may be rewritten.** Without stacks, a set with a PR is public
and only ever gains commits, until it is unpublished and has no PR. With stacks, "has a PR" splits in two, both
worked out from the graph, never stored:

- **stacked**: it has a PR and an unmerged dependency in its repo. Unlinked,
  it is re-synced like a private set: replayed onto its dependency's new
  tip and force-pushed with a lease. Linked, it is left for GitHub to move
  (*When the set below moves*). A merge of the set below pushed onto it
  (GitHub's "Update branch" button) is taken as Rebase stack would be: the
  set's base becomes that set's tip. A set holding merges is replayed as
  one commit of its whole change, so what a merge settled or added is
  kept. Any other merge commit pushed onto it (main's, say) parks it
  (`pushed-merge`), as on a private set, and status gives the push that
  takes the merge back off; so the landing folder's `CLAUDE.md` says
  `git pull --rebase`;
- **public**: it has a PR and every dependency in its repo has merged (the
  bottom of a stack, or a plain front set). As before: main is merged in
  when needed, never rebased.

**When the set below moves** without merging (a review fix pushed to it, a
force-push accepted with `queue resolve`, main merged into the bottom),
the linked PRs above stay where they are. GitHub then shows **Rebase
stack** in the merge box, and requires it before anything in the stack
merges. Only that server-side rebase keeps approvals where a PR's own diff
is unchanged, even with "dismiss stale approvals" on; a force-push of
Choros's counts as new commits and dismisses them. GitHub has no API for
it (`PUT pulls/N/update-branch` refuses stacked PRs, GraphQL's
`updatePullRequestBranch` isn't stack-aware, and `gh stack rebase` rebases
locally and pushes, like Choros), so someone presses it. Until then:

- status notes the PR ("the set below moved: press Rebase stack on GitHub")
  and sets `behind_in_stack`; the pass report says so once;
- the merge head holds the line as it was, so new work starts without the
  fix below until the stack is rebased;
- GitHub's rebase, when it comes, is adopted as after a merge (*a set
  further down merged*, below);
- a set the move would leave with nothing of its own still folds into the
  set below (*A PR left with nothing of its own*), since GitHub would close
  its PR; and one the move conflicts with is re-synced as before (resolved
  or parked), since the button can't resolve a conflict. Both are checked
  with `git merge-tree`, without a replay.

Once Choros has replayed the set below itself (after a merge GitHub didn't
restack within the grace period, below), the line above is Choros's: it is
replayed in the same pass, as before.

**When a set merges, GitHub moves the line above it.** It points the next
PR at main and rebases and force-pushes every linked branch above, dropping
the merged set's commits (squash included): within seconds for two PRs, and
a long stack may take longer. Choros doesn't race it: for 5 minutes after a
pass first sees a merge (`RESTACK_GRACE_SECS`, from `merged_seen_at`), no
linked set above the merged one, anywhere up the line, is re-synced or has
main merged in. GitHub's pushes are taken whenever they come: a linked set's
branch that moved to commits not on its recorded tip is adopted when
GitHub's rebase explains it:

- **the set it sat on merged** (it is now the bottom): `X = merge-base(new
  tip, origin/main)`. Adopt when X is past the main the set was built on
  and the new tip holds the merged set's commits only where main has them
  (a merge commit keeps them; a squash drops them). Record base
  `{main: X, no deps}`.
- **a set further down merged**, or the set under it moved: adopt when
  the new tip sits on the adopted tip of the set under it. Record base `{main unchanged, deps:
  [(that set, its tip)]}`, exactly what `desired_base` would give, so the
  next pass doesn't rewrite it again.

Sets are visited in graph order, so each sees the tip adopted under it in
the same pass. Any other move parks the set `diverged`, as today. If GitHub
hasn't moved a branch within the 5 minutes, the pass re-syncs it itself. A
rebase of GitHub's that turns up after that is still adopted, not parked:
once a set below has merged, a new tip on the set under it is taken though
that set didn't move, and one on main is measured against the merged sets
(past the main each sat on, holding none of their commits off main), since
main may have moved on since GitHub's rebase. Without a merge below, a
rewrite of the set's own commits parks it `diverged`. An adopted set's clean
landing folder follows it.

**A closed PR in a stack** parks itself and everything above it, as any
closed PR does; GitHub keeps it in the stack, closed. Dropping it (`choros
queue drop`, after closing it on GitHub) repairs the stack. GitHub refuses
to change a stacked PR's base, and refuses a link that leaves out a member,
closed ones included, so the repair goes:

1. `gh stack unstack <stack>`: the stack is dissolved; PRs stay open.
2. The set above inherits the dropped set's dependency as usual, is
   replayed onto it and force-pushed.
3. Its PR is pointed at that set's branch (`gh pr edit --base`), or main.
4. The stack's open PRs are linked again, bottom to top.
5. The dropped set's branch is deleted by the first pass that finds no
   open PR based on it: GitHub closes any PR whose base branch
   disappears. One whose replay parked keeps it until it moves.

After that GitHub treats the new stack like any other (verified: merging
its bottom rebased the PR above onto main).

**A PR left with nothing of its own** is closed by GitHub, and GitHub won't
merge a stack through a closed PR. Two ways it happens:

- **GitHub's rebase after a merge** (the set's change reached main some
  other way): GitHub counts that PR as merged, not closed, and rebases the
  next one straight onto main. The pass sees a merge and adopts the rest.
  Nothing to do.
- **Choros's own replay** (a fix on the set below did the same thing): the
  empty branch is never pushed. The set folds into the one below: it
  leaves the queue, its labels and sessions are added to that set (so its
  tasks finish when that set merges), and its commits aren't handed back,
  since that set has them. Its PR is closed with a note pointing there,
  and PRs stacked on it move down onto that set, as on a drop. With no set
  below (it was replayed onto main after that set merged), its change is
  already on main: its PR is closed and the set counts as merged.

**Merging.** You merge from GitHub as before; merging a stacked PR merges
the ones under it with it, and the next pass sees them all merged. `gh pr
merge` refuses any PR in a stack ("must be merged using the asynchronous
merge REST API"); `gh stack merge N` works. Choros merges a PR itself only
in instant mode, which makes no sets, so it needs no change.

**Status.** A stacked set's `state` is `stacked`, and its `review` is the
same `{draft, unanswered, approved}` a front set gets. `unlinked` is true
for a stacked PR not yet in a GitHub stack, and `behind_in_stack` for a
linked one waiting for Rebase stack; the graph notes both.

**CI.** A stacked PR runs `pull_request` workflows on every re-sync, like
`on: push` ones on private branches; a review fix low in a stack re-runs CI
for every PR above it once Rebase stack moves them.

## Landings and sessions

`<trunk>/.choros-config/queues/<queue>/landing/landing-N/` is a choros workspace: a
`.choros-meta.toml` with `parent = "<source workspace>"` and
`landing = { queue, n }`, a reference clone of the repo on `<queue>/landing-N`,
the usual agent provisioning, and a `CLAUDE.md` saying the branch may be
updated by Choros (pull before working; push review fixes as new commits).
Choros commands find the trunk by walking up to `.choros-config`, so they work
inside a landing. `landing` is a reserved workspace name.

**Session fork, at land time.** Claude Code (verified on 2.1.307) forks a
session into another directory without touching its files: from the landing
folder,

```
claude -p --resume <source-id> --fork-session --session-id <fork-id> -n "<queue> landing-N" "<handoff note>"
```

finds the source session, writes the fork under the landing folder with full
history and the id we chose. Forking at land time (one cheap turn) freezes the
context at the moment of landing — a lazy fork after `land continue` would
also capture the next task — and the handoff note closes the half-finished
`land` tool call the source session is in. `choros landing open N` then runs
`claude --resume <fork-id>` there.

**Which sessions:** `--session` if given; else `CLAUDE_CODE_SESSION_ID` (set
by Claude Code in its Bash tool's environment); else, from a raw terminal, the
Claude Code sessions whose working directory is inside the land's scope and
that were modified since the previous land, discovered the way `choros agent
ls` does. The most recent is the primary fork `landing open` resumes;
`landing open N --session ID` picks another.

Claude Code deletes sessions inactive for `cleanupPeriodDays` (default 30);
dev-setup's Claude settings should raise it so landing forks survive long
reviews.

## Status

`choros status`: inside a workspace, the queues it is bound to; in a
branch-space, the queues scoped to it or below and those its workspaces are
bound to; at the trunk (or with `--all`), every queue there; outside any
trunk, every queue of every registered trunk. Per queue, the open sets are
drawn as `git log --graph` draws commits: each set above the sets it lands
after, and those after nothing in the queue above main. Each set's line
gives its number, state (queued / front / closed), PR title, repo, PR
number and review; lines under it say what's wrong (parked and why, waiting
on a parked or closed set, a set it is known to clash with, a dirty landing
folder) or name a set in another queue it waits for. Merged sets are
counted, not drawn. Then come the diffbase and the workspaces that need a
sync; `--landing` leaves those out, as does `choros queue NAME --landing`,
which shows one queue. `choros queue NAME --front` draws only the sets with
a PR, draft or not; `--front N` adds N layers of the sets after them, so
`--front 1` shows what opens next too. How many are left out is counted.

`choros status --json` is the same report for tools, merged sets included:
`{"queues": [{trunk, name, repos, sets, needs_sync, diffbase,
diffbase_park}]}`. Other tools read each set's `n`, `repo`, `state`
(`queued`, `stacked`, `front`, `merged`, `closed`), `title`, `pr` (`{number, url}`),
`review`, `sessions` (`[{source, fork}]`) and `labels`, so those names stay
fixed. `review` is `{draft, unanswered, approved}` for a front or stacked set
once a pass has seen its PR, and null otherwise. `unanswered` means someone besides
the PR's author commented or reviewed after the author last commented,
reviewed or wrote a commit; an approval with nothing written in it doesn't
count. `approved` is GitHub's review decision, or, where the repo requires no
reviews, that some reviewer's latest verdict approves and none asks for
changes.
Dropped sets are left out. Beside `queues`, `instant` lists the instant-mode
lands in the same scope (by the workspace they came from), each
`{repo, workspace, commit, pr, labels, sessions}`, with `pr` a number or
null and `sessions` the source ids.

`choros events [--since N] [--follow]` is for a tool that keeps its own
picture of the queues, so it needn't ask for the whole report each time. A
trunk logs, in `.choros-config/events.db`, each set's line again whenever
it changes (as `status --json` gives it, less `landing_dirty`; a set that
leaves the queue comes once more as `dropped`), and each instant-mode land:
`{seq, trunk, queue, set}` or `{seq, trunk, instant}`, a line of JSON each,
numbered from 1. A log begins with everything its trunk already held, so
reading from 0 gives the whole picture. `--since N` gives what came after
N, and fails when the log never reached N, which tells a reader its number
is another log's. `--follow` keeps giving events as they come, until its
reader is gone. Choros keeps no word of who reads. `choros trunks` lists
every trunk, for a reader that follows them all.

`choros status --prompt` prints one short token (`⇣sync`, `!resolve`, or
nothing) from local files only — no git, no network, no lock — for the bash
prompt and Gnomon.

`choros repo sync` (in a workspace or repo): rebase unlanded commits onto the
current merge head, in place, and update `base`. Explicit only.

## The queue TUI and recovery

`choros queue -i [NAME]`: the graph as a list of landing-sets with deps, state and
PR. Edit deps of *private* sets (add, remove, cross-queue ordering edges),
change a workspace's binding, drop a set. Edits are validated (acyclic, through other queues too; no
same-repo cross-queue edges; public sets cannot gain deps) and trigger a
re-sync and merge-head rebuild, conflicts parked as usual.
`choros landing deps N SET,…|none` makes the same edit without the TUI,
replacing the set's whole list. With `--unpublish` it also takes a public
set: its PR is closed and the set is private again, rebuilt on its new
dependencies, and its next PR names the closed one. A set that had main
or other merges pushed onto it is rebuilt as one commit of its whole
change, as any replay of merges is. Not while a set with a
PR waits on it, as that PR is built on it: unpublish from the top down.

`choros queue drop <set>` removes a queued set (its dependents re-sync without
it). Its commits go back to the workspace that landed them: otherwise that
workspace's next sync would take them out, as no longer in the merge head.
The next `choros repo sync` or land replays them onto the merge head, under
any work done since, as unlanded. The set's tip stays in the sync clone under
`refs/choros/returned/<n>`.

Landing again from a workspace always makes a new set. Changes to a set still
in the queue go through its landing folder, and the land says so when the
workspace has one open. `choros queue doctor` reconciles `queue.db` with origin and GitHub.

## Code layout

Choros becomes a cargo workspace:

- `crates/choros-core` (lib): today's domain — workspaces, registry, git,
  caches, agent provisioning. Extracted in a move-only commit first.
- `crates/choros-land` (lib): the engine — queue config and state, the graph,
  land, sync, merge-head build, parking and resolution, PR lifecycle. Talks to
  GitHub through a small `Forge` trait (create PR, view PR, read repo settings,
  merge PR) and to Claude through a small `Resolver` trait (resolve a parked
  operation; fork a session); real impls shell out to `gh` and `claude`.
- `crates/choros` (bin): the CLI and TUIs.
- `crates/chorosd` (bin): the daemon loop.

**Tests** use real git in temp dirs (a bare repo as origin), a fake `Forge`
holding PR state in memory, and a fake `Resolver` applying scripted
resolutions. Stories, not mechanisms: land two sets and merge the front;
squash-merge then re-sync a chain; a set with two deps after one is
squash-merged keeps the other's and main's content; review commits on the
front re-sync its dependents; conflicting forks settled at land time; a
recorded resolution handed to the resolver; a public set behind main left
alone until it conflicts, then merged into; a closed PR parks its subtree and
leaves the merge head; a crash mid-pass heals on the next pass; two lands
serialize on the lock; a workspace that merged main in lands only its own
commits.

## Decided elsewhere, later

- A configurable test gate on re-sync and dependency edits.
- An automated review process of your own.
- A standing "trust the agent" policy that would let the daemon resolve
  unattended (it would then have to run Claude under launchd).
- A custom land-the-plane skill (drives `choros land` with `--title`,
  `--body-file`; the session id comes from the environment).

## Implementation notes

Where the build departs from the plan above, and why:

- **Per-workspace landing data lives in `.choros-landing.toml`**, not in
  `.choros-meta.toml`. The meta file is choros-core's; keeping landing out of
  it means core knows nothing about queues, and only the engine reads or
  writes the landing data.
- **`choros queue sync` runs the pass in-process** rather than poking the
  daemon over a socket. The queue lock makes the two equivalent, and it
  works whether or not `chorosd` is running. The daemon's interval is
  `CHOROSD_INTERVAL_SECS` (default 120); `chorosd --once` runs one tick.
- **The resync agent keeps its notes in the sync clone's `CLAUDE.md`**,
  listed in `.git/info/exclude` so it can never be staged into a resolution
  (and skipped when the repo tracks its own). Rotation starts a fresh session
  that reads those notes; old session ids stay in `queue.db`.
- **Bases always include main.** A set's `BaseSpec` records the main commit it
  was built on and keeps it until a dependency merges past it, so the merge
  head and every set's base are built by the same function (start at main,
  merge in leaves, fast-forward where possible) and a fresh land never
  re-syncs on the next pass.
- **Parks retry when their inputs change.** Each park records what conflicted
  (`on`); a pass that finds different inputs (a dependency moved, main
  moved) simply tries again, so a conflict that went away clears itself.
- **A workspace rebase remembers where it was headed** (`pending` in
  `.choros-landing.toml`). A sync or fork land that stops on a conflict can be
  finished by hand (`git rebase --continue`) and the land re-run; landing
  resumes from the commit the rebase was headed for. A fork moved onto the
  sets it clashes with also remembers them (`fork_deps`) for the re-run.
- **Pushes are journalled** (`pending` on the set): written before a
  rewritten tip is pushed, cleared after. A crash in between, or a refused
  push, resolves to whichever tip origin actually has. A refused push holds
  back that set only.
- **A merge commit pushed onto a private set parks it** (`pushed-merge`); its
  commits could no longer be replayed one by one.
- **A clash in the merge head parks one set, not the queue.** The leaf
  already known to clash with the other's work (else the newer) is parked
  out of the merge head with what builds on it, and the pair is noted
  (`conflicts_with`) so the same set is parked when they meet again;
  everyone else keeps landing. It is
  retried when the merge head it would join changes, or by `choros queue
  resolve`.
- **Opening a PR is idempotent**: an open PR for the branch is adopted rather
  than a second one attempted, so a pass that died after opening one heals.
- **The engine does not read the environment**: the CLI passes
  `CLAUDE_CODE_SESSION_ID` in as `LandRequest::env_session`.
- **State is one SQLite file per queue**, read and written whole by the
  engine at each step. It does not replace the queue lock, which guards the
  sync clone's one git worktree; and the crash windows that matter (GitHub
  against local state, the workspace file against the queue file) span
  stores no database can make atomic, so write-then-reconcile and idempotent
  lookups stay.
- **Driving a conflict yourself (`c`) still holds the queue's lock** while
  Claude Code is open. Other lands wait, and say they are waiting. Releasing
  the lock mid-conflict needs a git worktree per parked conflict (the daemon's
  recovery would otherwise wipe a half-done resolution); not yet.
- **`choros archive` and `choros repo add` still assume top-level
  workspaces**; inside a landing folder use the landing commands.
  `find_workspace` (core) is what the engine uses to find the trunk from
  anywhere, landings included.

## Decision log (the user's words, from the design grill)

Round 1:
1. multiple things can be at the front and yes its when their dependencies are merged.
2. I could be starting multiple spaces off of the merge head in parallel, and for those to have no dependencies. But I also want the ability to manage the diffbases of things in the queue so I can introduce a fork and I have some kind of automated check tell me the tests still pass or something - might require an AI to fix conflicts or something cool
3. I would think pushed to origin as branches. branch names should be something like `<choros-workspace-name>/landing-1`
4. Merge head gets rebuilt every land. [...] I would like a custom land the plane skill.
5. The queue will be per repo by default but I can manually edit and add a cross repo dependency
6. Add new commits for sure, our queue graph needs a concept like landing-set that translates 1 to 1 with a pr
7. Different repos are different. We will encounter merge commit and squash both
8. I press merge
9. I want it to be draft PR but I will want this configurable. Later I will even want my own sort of review process automated
10. I will want to be able to configure landing to instant merge, so yeah default mode is no queue and landing will merge
11. Re-synced automatically
12. I want choros to manage a claude code resync agent for me for a given merge queue. It will track the claude session uuid for it and such and give it to it. Upon a sync error, I will get an option to a) trust the agent and push, b) have the agent do it, print git diff, choose to push or intervene, c) intervene with claude code opened right away and I drive
13. (landing contents) Option A: a landing is a small choros workspace. When I land a changeset, I may land archive or land continue, but I will be explicit, so those are two commands.
- Also: only the things at the front of the queue go to GitHub for review. I want a merge head. Build our own engine.

Round 2:
1. I want a chorosd daemon to help manage choros now
2. choros status should tell me. Outside of a choros workspace it will tell me about every merge queue, within a workspace, only about merge queues managed there.
3. dependency graph lives only on this mac
4. [merge head] force pushed by default, but that will be a merge queue setting, so we can also hide it
5. when you land its a merge to the current merge queue head so all commits and such
6. it has to merge to the current merge queue head which means we wont naturally get forks unless we try. If we do land continue/archive fork then because of the fork it presents a tui option list of which should be dependencies
7. live workspaces need to be synced explicitly. We can show a status line in bash and Gnomon that choros needs resync
8. our merge queue needs a name: `<merge-queue>/landing-N` ... its possible merge queues cross workspaces
9. rebuilt is easiest and best. I am fine if the commit history for the pr I send out is mostly lost. If I update mid pr review that is different
11. [dependency editing] a tui
12. [test gate] can be configured in the future, ignore for now, trust the resync agent on merge conflicts and otherwise yolo it
13. landing queues need names, so `landing/<queue_name>/_sync/<repo>`
14. [a/b/c] asked on every error
15. [PR content] just merge what commits we had
16. [merge method] read from github's setting for the repo
17. [instant merge: direct push or PR then merge] support both
18. If I am in a repo when I call it, it applies to that repo, if in the workspace root, then all repos.
19. [session file layout] if we can avoid depending on it, lets try → verified avoidable
20. [which session] The one I call land from, or if just raw terminal, then every claude code session in the scope landed
21. landing archive goes archive automatically and landing continue lets you keep editing
22. Crate but not binary - chorosd would be its own binary

Round 3:
- Queues can be configured by workspace or by choros root of multiple workspaces.
- The land the plane skill should record the proposed PR text at time of land; otherwise it should be blank.
1. [conflicting forks in the merge head] ask each time (resolve in merge head, or make it a dependency) — but if we fixed the merge conflict for the merge head, we have a record of how to fix it later.
2. [public PR behind main] leave it alone unless it conflicts or the repo requires up to date; then merge main in.
3. [fork with no deps] starts from main, otherwise its not really a fork; it fast-tracks changes straight to main.
4. [concurrent lands] a lock.

Review (Opus 5.5) adopted as defaults, user may veto:
- A normal land syncs the workspace onto the merge head first, so land-time conflicts are resolved in place by the session that wrote the code (a land is an explicit act, consistent with "synced explicitly").
- The fork-or-dependency question is asked at land time, before a PR opens; public sets never move behind others.
- A closed PR parks its subtree out of the merge head.
- Raw-terminal session selection: sessions in scope modified since the previous land.
- A workspace-scoped queue replaces the root queue for that repo; cross-queue edges are cross-repo ordering only. (Superseded by round 4: one queue takes every repo.)
- Lands into a queue with parked sets are accepted.
- The daemon never runs Claude; the agent runs from `choros queue resolve`. (Superseded: the daemon resolves on its own, within limits.)
- Landing folders from `land continue` are archived on merge too.
- Sessions are forked eagerly at land time.

Round 4 (multi-repo queues):
- "the queue should be for my whole branch, it should handle repo segmentation by default internally by itself and not be scope per repo. By branch, I mean branch space"
- "if I want to define a dependency across repos I should be able to. You don't need a lane to accomplish this, youjust need that by default the deps for a new landing set are the latest landing sets in the same repo"
- "If they are different landing sets, then give them different numbers. for now, choros land at workspace level will just make a landing set in each repo as a convenience wrapper type thing"
- [how workspaces find their queue] the scope decides: a queue scoped to a branch-space takes every workspace under it; binding is only needed for a trunk-wide queue ("I think C is the best no nonsense change for right now").

Round 5 (stacked PRs, ergon_choros/6gfb):
- [drafts] "team members arent going to review draft PRs because they are drafts, but thats not true for the native stacks"
- "I am thinking native stacks, where in our toml we turn it on and a cap on how many prs at a time when using the feature"
- "you can only have 1 parent to be a stack, but I am thinking that we should prioritize the longest lineage so to speak to reduce the critical path, rather than simply time based."
- "The cap should apply once we start stacking, if our cap is 5, we may have 7 parallel unstack pr reviews, or 2 who have no deps plus 3 stacked."
- [building stacks] choros calls `gh stack link`.
- [graph grows later] a PR once stacked stays in its stack; free cap slots also go to the longest line first.
- [a set emptied mid-stack by a replay] its labels move to the set below; it leaves the queue, its commits not handed back.
- Mid-stack: "Choros repairs on drop".
- [approvals] "I just had to force push to fix a base of a stack and then choros force pushed the rest of the stack but the problem is that kicks approval whereas if I use github ui ... to rebase the stack on top of the new base then it keeps approvals" → with no API for Rebase stack, a linked stacked PR whose set below moved waits for someone to press it.
- Stacked PRs follow `pr.draft`; the cap counts per repo; `--json` gives stacked sets the state `stacked`; after a merge Choros leaves GitHub one pass to rebase the stack before re-syncing it itself.
- [a long stack restacks slower than 10s] "10 seconds * 5 is 50 seconds, so should we consider adjusting our time tolerance?" → watch GitHub's progress with a time cap (5 minutes), and take GitHub's rewrite onto the right base even after Choros replayed (only once a set below has merged; a teammate's rewrite still parks).

Round 6 (where landings live):
- "Can we move landings to under the .choros config under queues such that each queue has its own landing/ folder" → landing folders in `queues/<queue>/landing/`, the sync clone and check worktree beside them in `queues/<queue>/`.
- [existing queues] moved on the queue's next lock, with each landing's Claude sessions moved so they still resume.

Round 7 (a stacked PR showing main's diff):
- "Uhh, whats up with pr 142? It says its a doc pr but there are 4k lines that arent about docs?" → a set stacks only on the set below's tip alone ("Option 1 for sure"); one that conflicts there stays private (chosen over the agent trying first).
- [a pass hung on a dead fetch for 7 hours, two lands waiting on its lock] "Yes please fix choros to have a timeout" → network git and `gh` calls stop after 5 minutes, clones after 30.
- [`queue resolve` couldn't free landing-26 and landing-27, parked on "Update branch" merges of the set below] "lets do 3" → a merge of the set below onto a stacked set is adopted; any other pushed merge stays parked, and status says how to push it back.
