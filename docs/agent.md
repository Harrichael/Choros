# Landing work with choros

Run `choros here` first: it says what this folder is, which queue each repo
lands into, and whether the repo has a check.

In a branch-space, `choros work NAME REPO…` makes a workspace in it; you can
keep several. In a workspace, each repo is its own clone on its own branch.
Commit there, then land:

    choros land continue [flags]

Inside a repo it lands that repo; at the workspace root, each repo with
unlanded commits. Each land makes a new landing-set, and so a new PR, from
the commits since the last land. Keep working and land again as you go.

    (no --deps)                 on only what the commits need (below)
    --deps SET,…|none           on only these sets (3, landing-3, otherq/3);
                                none: on main. This workspace's own earlier
                                sets are always kept
    --deps HEAD                 on top of everything queued in the repo
    --force                     land without running the check
    --title T, --body-file F    the PR's title and body. The body tells the
                                reviewer what changed and why, in the repo's
                                PR template; leave out landing-sets and
                                dependencies. Landing without one shows the
                                template to fill
    --label L                   text kept on the set for other tools
                                (repeatable); choros never reads it, but a
                                trunk's context hook may show it to whoever
                                resolves a conflict
    --priority pN               how urgent, p0 the most to p4; a plain land
                                goes ahead of a less urgent set it meets
                                only in its lines, if that set has no PR
    --session ID                the session to fork into the landing folder;
                                by default, the one running the land

`choros land archive` ends a workspace's work: it lands what is left, if
anything is, and archives the workspace (into `.choros-config/archive/`),
as `choros archive` does without landing or telling the land hook. Run on
the workspace your own session is in, either leaves the
folder where it is until the session closes; commits made after a
`land archive` and not landed keep it from being archived.

## The check

Every land into a queue runs the repo's check on the new set's tip: its
dependencies plus your commits. A failing check refuses the land and names
a log of its output; fix the commits and land again. `--force` skips it,
for when the check itself is what's broken.

A plain land starts on main, takes in the queued sets your commits can't
replay without, and checks the result. A set they only clash with side by
side, it lands behind, so the two PRs never conflict on GitHub; where the
lines meet is settled by a tool when one can, and otherwise the land moves
your workspace onto the queue and stops on the conflict for you to settle.
If the check fails, it looks for the set the check
needs, and lands on the fewest sets it passes with, saying which and why.

The check goes in `<trunk>/.choros-config/repos.toml`; a queued repo
without one can't land short of `--force`:

    [app]
    check = "cargo check --workspace"   # run at the repo root

## After landing

`choros status` shows each set; `! parked` means a conflict to resolve.
`choros landing show N` shows one: its PR, what it waits on, its landing
folder and what holds it up. Every command answers `--help`.
To change an open set, such as for review fixes, work in its landing folder,
`<trunk>/.choros-config/queues/<queue>/landing/landing-N`: commit and `git push`, and the commits
join the set (a rewrite doesn't). `choros landing open N` resumes the
session forked there. `choros landing path N` lists what has to merge
before landing-N can, round by round. `choros landing deps N SET,…|none`
replaces what landing-N waits on; once its PR is open, `--unpublish` closes
that PR to do it, and the set's next PR names the closed one. `choros landing log N` lists each
change made to landing-N: the land, then whatever was done on its branch
since and who wrote it.
