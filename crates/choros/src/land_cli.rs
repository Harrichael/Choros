//! `choros land`, `sync`, `status`, `queue …` and `landing open`: the CLI
//! over the landing queue engine.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use choros_land::agent::{self, AgentSlot, Claude, ConflictBrief};
use choros_land::engine::{Conflict, ConflictHandler, Env, Handled, PassReport};
use choros_land::forge::Gh;
use choros_land::land::{self, Deps, LandRequest};
use choros_land::mend::By;
use choros_land::queue::{self, Queue};
use choros_land::state::{ChangeBy, Dep, LandMode, ParkOp, PrSpec, QueueConfig, Scope, parse_pr_list};
use choros_land::{admin, diffbase, status};
use color_eyre::eyre::{Result, eyre};

use crate::choros;
use crate::set_graph;
use choros_core::space;

/// What the engine needs, owned, so an `Env` can borrow it.
struct Tools {
    gh: Gh,
    claude: Claude,
}

impl Tools {
    fn for_trunk(trunk: &Path) -> Tools {
        let gh_dir = trunk.join(choros::CONFIG_DIR).join("gh");
        Tools {
            gh: Gh::new(gh_dir.exists().then_some(gh_dir)),
            claude: Claude::default(),
        }
    }

    fn env(&self) -> Env<'_> {
        Env {
            forge: &self.gh,
            agent: &self.claude,
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
}

fn trunk_here() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    space::find_trunk(&cwd).ok_or_else(|| eyre!("not under a choros trunk (no .choros-config above here)"))
}

/// The queues `choros queue -i` and `landing open` offer from here, narrowed
/// like `choros status`.
fn visible_here(trunk: &Path) -> Result<Vec<String>> {
    let cwd = std::env::current_dir()?;
    Ok(status::visible_queues(&cwd, None, false)?
        .into_iter()
        .filter(|(t, _)| t == trunk)
        .map(|(_, q)| q)
        .collect())
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn usage(msg: &str) -> ! {
    eprintln!("usage: {msg}");
    std::process::exit(2);
}

pub fn run_land(args: Vec<String>) -> Result<()> {
    let mut it = args.into_iter();
    let mode = match it.next().as_deref() {
        Some("continue") => LandMode::Continue,
        Some("archive") => LandMode::Archive,
        _ => usage("choros land continue|archive [--deps SET,…|none|HEAD | -i] [--force] [--title T] [--body-file F] [--label L]… [--priority pN] [--session ID]…"),
    };
    let mut pick = false;
    let mut deps: Option<Deps> = None;
    let mut force = false;
    let mut title = None;
    let mut body = None;
    let mut labels: Vec<String> = Vec::new();
    let mut priority = None;
    let mut sessions = Vec::new();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-i" | "--interactive" => pick = true,
            "--deps" => {
                deps = Some(match it.next().unwrap_or_default().as_str() {
                    "HEAD" => Deps::Head,
                    "auto" => return Err(eyre!("a plain land already lands on as little as it needs; drop --deps auto")),
                    list => Deps::Picked(parse_deps(list)?),
                })
            }
            "--force" => force = true,
            "--on-conflict" => {
                return Err(eyre!("--on-conflict is gone: a land that clashes with a queued set always goes behind it"));
            }
            "--title" => title = it.next(),
            "--body-file" => {
                let path = it.next().ok_or_else(|| eyre!("--body-file needs a path"))?;
                body = Some(std::fs::read_to_string(path)?);
            }
            "--label" => match it.next() {
                Some(l) if l.is_empty() => return Err(eyre!("--label needs text")),
                Some(l) if labels.contains(&l) => {}
                Some(l) => labels.push(l),
                None => return Err(eyre!("--label needs text")),
            },
            "--priority" => {
                let given = it.next().unwrap_or_default();
                priority = match given.as_str() {
                    "p0" | "p1" | "p2" | "p3" | "p4" => Some(given.as_bytes()[1] - b'0'),
                    _ => return Err(eyre!("--priority takes p0 (most urgent) to p4, got `{given}`")),
                };
            }
            "--session" => sessions.push(it.next().ok_or_else(|| eyre!("--session needs an id"))?),
            other => return Err(eyre!("unknown option {other}")),
        }
    }
    let cwd = std::env::current_dir()?;
    let (trunk, ws) = choros::find_workspace(&cwd)?;
    let deps = match (deps, pick) {
        (None, false) => Deps::Least,
        (Some(_), true) => return Err(eyre!("pass --deps or -i, not both")),
        (Some(d), false) => d,
        (None, true) if !interactive() => return Err(eyre!("no terminal to pick in; pass --deps SET,…|none|HEAD")),
        (None, true) => Deps::Picked(pick_fork_deps(&trunk, &ws, &cwd)?),
    };

    let tools = Tools::for_trunk(&trunk);
    let mut handler = Interactive::default();
    let req = LandRequest {
        cwd,
        mode,
        deps,
        force,
        title,
        body,
        labels,
        priority,
        sessions,
        env_session: std::env::var("CLAUDE_CODE_SESSION_ID").ok(),
        session_process: choros_core::process::agent_above(),
    };
    let handler: Option<&mut (dyn ConflictHandler + 'static)> =
        if interactive() { Some(&mut handler) } else { None };
    let out = land::land(&tools.env(), &req, handler)?;
    for l in &out.landed {
        match (&l.queue, l.n) {
            (Some(q), Some(n)) => {
                let st = Queue::open(&trunk, q)?.read_state()?;
                let where_ = match st.sets.get(&n).and_then(|s| s.pr.as_ref()) {
                    Some(pr) if choros_land::graph::stacked(&st, n) => format!("stacked: {}", pr.url),
                    Some(pr) => format!("at the front: {}", pr.url),
                    None => "queued".to_string(),
                };
                eprintln!("{} → {q}/landing-{n}, {where_}", l.repo);
                if let Some(dir) = &l.landing {
                    eprintln!("    landing: {}", dir.display());
                }
                if !l.forked_sessions.is_empty() {
                    eprintln!("    sessions forked: {}", l.forked_sessions.join(", "));
                }
            }
            _ => eprintln!("{} → merged to main", l.repo),
        }
        for n in &l.notes {
            eprintln!("    {n}");
        }
        for w in &l.warnings {
            eprintln!("    warning: {w}");
        }
    }
    if out.landed.is_empty() {
        eprintln!("nothing was left to land");
    }
    if let Some(w) = &out.hook_warning {
        eprintln!("warning: {w}");
    }
    // stdout carries only the archived path, for the shell function to leave
    // a workspace that has moved.
    if let Some(dst) = out.archived_to {
        println!("{}", dst.display());
    }
    if out.archive_waits {
        eprintln!("{}", choros_land::archive::WAITS);
    }
    Ok(())
}

/// `3` or `landing-3`.
fn set_number(s: &str) -> Result<u32> {
    s.trim_start_matches("landing-")
        .parse()
        .map_err(|_| eyre!("`{s}` is not a landing-set; write N or landing-N"))
}

/// `1,2`, `landing-1`, `other-queue/landing-3`, or `none`.
fn parse_deps(s: &str) -> Result<Vec<Dep>> {
    if s == "none" || s.is_empty() {
        return Ok(Vec::new());
    }
    s.split(',')
        .map(|part| {
            let part = part.trim();
            let num = |x: &str| -> Result<u32> {
                x.trim_start_matches("landing-")
                    .parse()
                    .map_err(|_| eyre!("`{part}` is not a landing-set; write N, landing-N or QUEUE/N"))
            };
            match part.split_once('/') {
                Some((queue, n)) => Ok(Dep::Cross {
                    queue: queue.to_string(),
                    n: num(n)?,
                }),
                None => Ok(Dep::Set(num(part)?)),
            }
        })
        .collect()
}

fn pick_fork_deps(trunk: &Path, ws: &Path, cwd: &Path) -> Result<Vec<Dep>> {
    let repo = cwd
        .strip_prefix(ws)
        .ok()
        .and_then(|r| r.components().next())
        .and_then(|c| c.as_os_str().to_str())
        .map(str::to_string);
    let repos = match repo {
        Some(r) => vec![r],
        None => choros::read_meta(ws)?.repos,
    };
    let mut queue = None;
    for r in &repos {
        if let Some(q) = choros_land::workspace::queue_for(trunk, ws, r)? {
            queue = Some(q);
            break;
        }
    }
    let queue = queue.ok_or_else(|| eyre!("no repo here lands into a queue"))?;
    let q = Queue::open(trunk, &queue)?;
    let st = q.read_state()?;
    let items: Vec<(Dep, String)> = st
        .sets
        .values()
        .filter(|s| s.is_open())
        .map(|s| (Dep::Set(s.n), crate::queue_tui::describe(&q, s)))
        .collect();
    let chosen = crate::queue_tui::pick(
        &format!(" {queue}: what does this fork depend on? (none = straight to main) "),
        &items.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>(),
        &[],
    )?
    .ok_or_else(|| eyre!("cancelled"))?;
    Ok(chosen.into_iter().map(|i| items[i].0.clone()).collect())
}

pub fn run_sync(args: Vec<String>) -> Result<()> {
    if !args.is_empty() {
        usage("choros repo sync");
    }
    let cwd = std::env::current_dir()?;
    let trunk = trunk_here()?;
    let tools = Tools::for_trunk(&trunk);
    let synced = land::sync_workspace(&tools.env(), &cwd)?;
    if synced.is_empty() {
        eprintln!("already on the merge head");
    } else {
        eprintln!("synced onto the merge head: {}", synced.join(", "));
    }
    Ok(())
}

pub fn run_status(args: Vec<String>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    if args.first().map(String::as_str) == Some("--prompt") {
        print!("{}", status::prompt_token(&cwd));
        return Ok(());
    }
    let (mut all, mut json, mut landings_only) = (false, false, false);
    for a in &args {
        match a.as_str() {
            "--all" => all = true,
            "--json" => json = true,
            "--landing" => landings_only = true,
            _ => usage("choros status [--prompt | --all] [--json | --landing]"),
        }
    }
    let config = choros_core::trunks::config_home();
    let report = status::report(&cwd, config.as_deref(), all)?;
    if json {
        #[derive(serde::Serialize)]
        struct Report {
            queues: Vec<status::QueueStatus>,
            /// Lands that went straight to main, which make no set.
            instant: Vec<choros_land::instant::Landed>,
        }
        let instant = status::instant_lands(&cwd, config.as_deref(), all)?;
        println!("{}", serde_json::to_string_pretty(&Report { queues: report, instant })?);
        return Ok(());
    }
    if report.is_empty() {
        println!("no landing queues here");
        return Ok(());
    }
    for q in report {
        print_queue_status(&q, landings_only, None);
    }
    Ok(())
}

/// The least of a PR title kept on a narrow terminal, before the rest of
/// the line is cut instead.
const TITLE_KEPT: usize = 16;

/// The terminal's width when lines should be cut to it: `COLUMNS` if set,
/// else the terminal's own, and never when piped.
fn columns() -> Option<usize> {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .or_else(|| {
            std::io::stdout()
                .is_terminal()
                .then(|| crossterm::terminal::size().ok().map(|(w, _)| w.into()))
                .flatten()
        })
}

fn ellipsize(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    if width == 0 { kept } else { kept + "…" }
}

/// A set's row after `head`: its title, cut first on a narrow terminal,
/// then its repo, PR, review and labels.
fn set_line(s: &status::SetLine, head: &str, columns: Option<usize>) -> String {
    let mut line = format!(" ({})", s.repo);
    if let Some(pr) = &s.pr {
        line.push_str(&format!("  #{}", pr.number));
    }
    if let Some(r) = &s.review {
        for (on, word) in [(r.draft, "draft"), (r.unanswered, "unanswered"), (r.approved, "approved")] {
            if on {
                line.push_str(&format!(" {word}"));
            }
        }
    }
    if let Some(p) = s.priority {
        line.push_str(&format!("  p{p}"));
    }
    if !s.labels.is_empty() {
        line.push_str(&format!("  [{}]", s.labels.join(", ")));
    }
    // The title gives way first, so what's after it stays readable.
    let title = s.pr_title.as_deref().unwrap_or("");
    let title = match columns {
        Some(c) => {
            let room = c.saturating_sub(head.chars().count() + line.chars().count());
            ellipsize(title, room.max(TITLE_KEPT))
        }
        None => title.to_string(),
    };
    let line = format!("{head}{title}{line}");
    match columns {
        Some(c) => ellipsize(&line, c),
        None => line,
    }
}

/// What to say under a set's row: what holds it up or needs doing.
fn set_notes(s: &status::SetLine) -> Vec<String> {
    let mut notes = Vec::new();
    if s.state == "closed" {
        notes.push("closed without merging: what's after it waits until it's reopened".into());
    }
    if let Some(p) = &s.park
        && p.op == ParkOp::PushedMerge
    {
        notes.push(format!(
            "! parked: a merge was pushed onto it that isn't of the set below as it is now; to go on, \
             push it back from its landing folder: git push --force-with-lease={b}:{on} origin {tip}:{b}",
            b = s.branch,
            on = p.on,
            tip = s.tip,
        ));
    } else if let Some(p) = s.park.as_ref().filter(|p| p.awaiting) {
        notes.push(format!(
            "waiting ({:?}) {}: a check or the resync agent runs on it with the queue let go",
            p.op,
            p.files.join(", ")
        ));
    } else if let Some(p) = &s.park {
        notes.push(format!("! parked ({:?}) {}", p.op, p.files.join(", ")));
    } else if s.blocked {
        notes.push("waiting on a parked or closed set".into());
    }
    if !s.conflicts_with.is_empty() {
        let with: Vec<String> = s.conflicts_with.iter().map(|n| format!("landing-{n}")).collect();
        notes.push(format!("clashes with {}", with.join(", ")));
    }
    if s.landing_dirty {
        notes.push("landing folder has uncommitted changes".into());
    }
    if s.unlinked {
        notes.push("not linked into a GitHub stack yet".into());
    }
    if s.behind_in_stack {
        let url = s.pr.as_ref().map(|p| format!(": {}", p.url)).unwrap_or_default();
        notes.push(format!("the set below moved: press Rebase stack on GitHub{url}"));
    }
    if let Some(w) = s.waiting.as_ref().filter(|w| !w.shown_by_the_graph()) {
        notes.push(w.to_string());
    }
    notes
}

/// Who holds the queue now, and how long since a pass, once that's long
/// enough to hold things up.
fn queue_notes(q: &status::QueueStatus) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(h) = &q.lock {
        notes.push(format!("locked by {h}"));
    }
    for job in &q.pending {
        notes.push(format!("pending, with the queue let go: {} for {}", job.waits_for(), job.what));
    }
    let since = q.last_pass.map(|t| choros_land::state::now_secs().saturating_sub(t));
    if since.is_some_and(|s| s >= STALE_PASS_SECS) {
        notes.push(format!("no pass for {}", choros_land::queue::how_long(since.unwrap())));
    }
    notes
}

/// Several daemon ticks: a queue passed over this long is being held up.
const STALE_PASS_SECS: u64 = 10 * 60;

/// A queue, its open sets drawn as a graph of what lands after what, and
/// what needs doing about them, for `status` and `queue NAME`. With
/// `landings_only`, just the sets. With `front`, only the sets with a PR
/// and that many layers of sets after them.
fn print_queue_status(q: &status::QueueStatus, landings_only: bool, front: Option<usize>) {
    let repos = if q.repos.is_empty() { "nothing landed yet".to_string() } else { q.repos.join(", ") };
    println!("{} ({repos}) @ {}", q.name, q.trunk.display());
    for note in queue_notes(q) {
        println!("  {note}");
    }
    // A merged set no longer holds anything back; JSON keeps it.
    let mut open: BTreeMap<u32, &status::SetLine> =
        q.sets.iter().filter(|s| s.state != "merged").map(|s| (s.n, s)).collect();
    let after: BTreeMap<u32, Vec<u32>> = open
        .iter()
        .map(|(n, s)| (*n, s.deps.iter().filter_map(|d| d.strip_prefix("landing-")?.parse().ok()).collect()))
        .collect();
    let mut hidden = 0;
    if let Some(layers) = front {
        let mut shown: BTreeSet<u32> = open.values().filter(|s| s.pr.is_some()).map(|s| s.n).collect();
        for _ in 0..layers {
            let next: Vec<u32> = after
                .iter()
                .filter(|(n, deps)| !shown.contains(n) && deps.iter().any(|d| shown.contains(d)))
                .map(|(n, _)| *n)
                .collect();
            shown.extend(next);
        }
        hidden = open.len() - shown.len();
        open.retain(|n, _| shown.contains(n));
    }
    // The graph draws only the lanes between shown sets.
    let after: BTreeMap<u32, Vec<u32>> = after.into_iter().filter(|(n, _)| open.contains_key(n)).collect();
    let width = open.keys().map(|n| format!("landing-{n}").len()).max().unwrap_or(0);
    let state_width = open.values().map(|s| s.state.len()).max().unwrap_or(0).max("queued".len());
    let columns = columns();
    let fit = |line: &str| match columns {
        Some(c) => ellipsize(line, c),
        None => line.to_string(),
    };
    for row in set_graph::draw(&after) {
        let (n, graph, under) = match row {
            set_graph::Row::Edges(graph) => {
                println!("{graph}");
                continue;
            }
            set_graph::Row::Main(graph) => {
                println!("{graph}main");
                continue;
            }
            set_graph::Row::Set { n, graph, under } => (n, graph, under),
        };
        let s = open[&n];
        let head = format!("{graph}{:<width$}  {:<state_width$}  ", format!("landing-{n}"), s.state);
        println!("{}", set_line(s, &head, columns));
        // Sets in this queue are lanes in the graph; one in another queue
        // can only be named.
        let elsewhere: Vec<&str> = s.deps.iter().filter(|d| d.contains('/')).map(String::as_str).collect();
        let after = (!elsewhere.is_empty()).then(|| format!("after {}", elsewhere.join(", ")));
        for note in after.into_iter().chain(set_notes(s)) {
            println!("{}", fit(&format!("{under}  {note}")));
        }
    }
    let merged = q.sets.len() - open.len() - hidden;
    if merged > 0 {
        println!("  ({merged} merged)");
    }
    if hidden > 0 {
        println!("  ({} further back not shown)", count(hidden, "open set"));
    }
    if landings_only {
        return;
    }
    print_diffbase(q);
    // Only the workspace you're in is yours to sync now.
    let here = std::env::current_dir().ok().and_then(|cwd| choros::find_workspace(&cwd).ok()).map(|(_, ws)| ws);
    let (mine, others): (Vec<_>, Vec<_>) = q.needs_sync.iter().partition(|ns| Some(&ns.workspace) == here.as_ref());
    for ns in mine {
        println!("  ⇣ {} ({}) needs `choros repo sync`", ns.workspace.display(), ns.repo);
    }
    let workspaces: BTreeSet<&PathBuf> = others.iter().map(|ns| &ns.workspace).collect();
    if !workspaces.is_empty() {
        println!(
            "  ⇣ {} behind the merge head; each needs `choros repo sync` before it lands",
            count(workspaces.len(), "other workspace")
        );
    }
}

/// `choros queue NAME`'s arguments, flags in any order.
struct Show<'a> {
    name: &'a str,
    landings_only: bool,
    front: Option<usize>,
}

fn show_args<'a>(args: &[&'a str]) -> Option<Show<'a>> {
    let mut show = Show { name: "", landings_only: false, front: None };
    let mut args = args.iter().copied().peekable();
    while let Some(a) = args.next() {
        match a {
            "--landing" => show.landings_only = true,
            "--front" => show.front = Some(args.next_if(|n| n.parse::<usize>().is_ok()).map_or(0, |n| n.parse().unwrap())),
            name if !name.starts_with('-') && show.name.is_empty() => show.name = name,
            _ => return None,
        }
    }
    (!show.name.is_empty() && !QUEUE_VERBS.contains(&show.name)).then_some(show)
}

/// Not queue names: one of these with its arguments missing is a mistyped
/// command.
const QUEUE_VERBS: [&str; 9] = ["new", "ls", "bind", "base", "sync", "resolve", "drop", "restore", "doctor"];

pub fn run_queue(args: Vec<String>) -> Result<()> {
    let trunk = trunk_here()?;
    let tools = Tools::for_trunk(&trunk);
    let env = tools.env();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(show) = show_args(&a) {
        print_queue_status(&status::queue_status(&trunk, show.name)?, show.landings_only, show.front);
        return Ok(());
    }
    match a.as_slice() {
        ["-i" | "--interactive"] => crate::queue_tui::run(&trunk, None, &visible_here(&trunk)?, &env),
        ["-i" | "--interactive", name] | [name, "-i" | "--interactive"] => {
            crate::queue_tui::run(&trunk, Some(name), &[], &env)
        }
        ["new", rest @ ..] if rest.contains(&"-i") => {
            let rest: Vec<&str> = rest.iter().copied().filter(|a| *a != "-i").collect();
            new_interactive(&env, &trunk, &rest)
        }
        ["new", name, rest @ ..] => {
            let scope = match rest {
                [] => Scope::Trunk,
                [flag, path] => scope_arg(&trunk, flag, path)?,
                _ => usage("choros queue new [-i] NAME [--workspace PATH | --branch PATH]"),
            };
            let q = Queue::create(&trunk, name, QueueConfig::new(scope))?;
            created(&trunk, &q);
            Ok(())
        }
        ["ls", rest @ ..] => {
            let names = match rest {
                [] => visible_here(&trunk)?,
                ["--all"] => queue::list(&trunk)?,
                _ => usage("choros queue ls [--all]"),
            };
            print_queues(&trunk, &names)
        }
        ["bind", repo, queue] => run_repo_bind(&env, repo, queue),
        ["base", "add", name, prs @ ..] if !prs.is_empty() => {
            let q = Queue::open(&trunk, name)?;
            let report = diffbase::add(&env, &q, &prs.join(" "))?;
            print_report(name, &report);
            let status = status::queue_status(&trunk, name)?;
            print_diffbase(&status);
            let conflict = status
                .diffbase_park
                .as_ref()
                .is_some_and(|p| p.conflict.is_some());
            if conflict
                && interactive()
                && !ask("resolve it now? [Y/n] ")?
                    .trim()
                    .eq_ignore_ascii_case("n")
            {
                let mut handler = Interactive { preset: None };
                let report = admin::sync(&env, &Queue::open(&trunk, name)?, Some(&mut handler))?;
                print_report(name, &report);
                print_diffbase(&status::queue_status(&trunk, name)?);
            }
            Ok(())
        }
        ["base", "rm", name, prs @ ..] if !prs.is_empty() => {
            let report = diffbase::remove(&env, &Queue::open(&trunk, name)?, &prs.join(" "))?;
            print_report(name, &report);
            print_diffbase(&status::queue_status(&trunk, name)?);
            Ok(())
        }
        ["base", name] => {
            let status = status::queue_status(&trunk, name)?;
            if status.diffbase.is_empty() {
                println!("{name} builds on each repo's main");
            }
            print_diffbase(&status);
            Ok(())
        }
        ["sync", rest @ ..] => {
            let names = match rest {
                [] => queue::list(&trunk)?,
                [name] => vec![name.to_string()],
                _ => usage("choros queue sync [NAME]"),
            };
            for name in names {
                let report = admin::sync(&env, &Queue::open(&trunk, &name)?, None)?;
                print_report(&name, &report);
            }
            Ok(())
        }
        ["resolve", name, rest @ ..] => {
            let preset = match rest {
                [] => None,
                ["--agent", "trust"] => Some('a'),
                ["--agent", "review"] => Some('b'),
                ["--agent", "manual"] => Some('c'),
                _ => usage("choros queue resolve NAME [--agent trust|review|manual]"),
            };
            if preset.is_none() && !interactive() {
                return Err(eyre!("no terminal to ask in; pass --agent trust|review|manual"));
            }
            let mut handler = Interactive { preset };
            let report = admin::sync(&env, &Queue::open(&trunk, name)?, Some(&mut handler))?;
            print_report(name, &report);
            Ok(())
        }
        ["drop", name, n] => {
            let n = set_number(n)?;
            let dropped = admin::drop_set(&env, &Queue::open(&trunk, name)?, n)?;
            print_report(name, &dropped.report);
            if let Some(note) = dropped_note(&dropped) {
                println!("{note}");
            }
            Ok(())
        }
        ["restore", name, n] => {
            let n = set_number(n)?;
            let q = Queue::open(&trunk, name)?;
            let report = admin::restore(&env, &q, n)?;
            println!("{name}: origin's landing-{n} is as the queue has it");
            if q.read_state()?.sets.get(&n).is_some_and(|s| s.status == choros_land::state::SetStatus::Closed) {
                println!("{name}: landing-{n}'s PR is closed; reopen it on GitHub for the queue to go on");
            }
            print_report(name, &report);
            Ok(())
        }
        ["doctor", name] => {
            for note in admin::doctor(&env, &Queue::open(&trunk, name)?)? {
                println!("{note}");
            }
            Ok(())
        }
        _ => usage(
            "choros queue NAME [--landing] [--front [N]] | queue -i [NAME] | queue ls [--all] \
             | queue new [-i] NAME [--workspace PATH | --branch PATH] | queue sync [NAME] | queue resolve NAME | queue drop NAME N | queue restore NAME N | queue doctor NAME \
             | queue base NAME | queue base add|rm NAME REPO#N[,N…]…",
        ),
    }
}

/// `--workspace PATH` or `--branch PATH`, checked against the trunk.
fn scope_arg(trunk: &Path, flag: &str, path: &str) -> Result<Scope> {
    let path = path.trim_end_matches('/');
    let below = Path::new(path)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    match flag.trim_start_matches("--") {
        "workspace" if below && trunk.join(path).join(choros::META_FILE).exists() => {
            Ok(Scope::Workspace(path.to_string()))
        }
        "branch" if below && space::is_branch_space(&trunk.join(path)) => Ok(Scope::Branch(path.to_string())),
        "workspace" => Err(eyre!("no workspace {path} in {}; give its path below the trunk", trunk.display())),
        "branch" => Err(eyre!("no branch-space {path} in {}; give its path below the trunk", trunk.display())),
        _ => usage("choros queue new [-i] NAME [--workspace PATH | --branch PATH]"),
    }
}

/// `queue new -i`: a question per setting, its default in parens. What the
/// command line gave is the default; otherwise the scope is the branch-space
/// you're in.
fn new_interactive(env: &Env, trunk: &Path, args: &[&str]) -> Result<()> {
    if !interactive() {
        return Err(eyre!("no terminal to ask in; drop -i"));
    }
    let (given, scope) = match args {
        [rest @ .., flag, path] if flag.starts_with("--") => (rest, Some(scope_arg(trunk, flag, path)?)),
        rest if rest.len() <= 1 => (rest, None),
        _ => usage("choros queue new -i [NAME] [--workspace PATH | --branch PATH]"),
    };
    let scope = match scope {
        Some(s) => s,
        None => match space::find_space(&std::env::current_dir()?) {
            Some(here) if space::is_branch_space(&here) => Scope::Branch(space::rel(trunk, &here)?),
            _ => Scope::Trunk,
        },
    };
    let name = question("queue name", given.first().copied(), |a| {
        Queue::check_name(trunk, a).map(|_| a.to_string())
    })?;
    let scope = question(
        "scope: trunk, branch PATH or workspace PATH",
        Some(&scope.to_string()),
        |a| {
            let scope = match a.split_once(' ') {
                _ if a == "trunk" => Scope::Trunk,
                Some((flag, path)) => scope_arg(trunk, flag, path.trim())?,
                None => return Err(eyre!("answer trunk, branch PATH or workspace PATH")),
            };
            Queue::check_scope(trunk, &scope).map(|_| scope)
        },
    )?;
    let mut config = QueueConfig::new(scope);
    config.push.merge_head = yes_no("push the merge head to origin", config.push.merge_head)?;
    config.push.private_sets = yes_no(
        "push landing branches before they reach the front",
        config.push.private_sets,
    )?;
    config.pr.draft = yes_no("open PRs as drafts", config.pr.draft)?;
    config.stack.enabled = yes_no("open PRs behind the front as GitHub stacked PRs", config.stack.enabled)?;
    if config.stack.enabled {
        config.stack.max_open = question(
            "open PRs per repo before stacking stops",
            Some(&config.stack.max_open.to_string()),
            |a| a.parse().map_err(|_| eyre!("answer a number")),
        )?;
    }
    config.agent.resolver.rotate_after = question(
        "resync-agent runs before it starts a fresh session",
        Some(&config.agent.resolver.rotate_after.to_string()),
        |a| a.parse().map_err(|_| eyre!("answer a number")),
    )?;
    config.agent.resolver.model = question("the resync agent's model", Some(&config.agent.resolver.model), |a| Ok(a.to_string()))?;
    config.agent.resolver.auto_resolve = yes_no("let the daemon resolve conflicts with the agent", config.agent.resolver.auto_resolve)?;
    let prs = question("PRs to build on until they merge, as repo#N (app#40,41 for two)", Some("none"), |a| {
        let a = if a == "none" { "" } else { a };
        Ok(parse_pr_list(a, None)?.iter().map(PrSpec::to_string).collect::<Vec<_>>())
    })?;

    let q = Queue::create(trunk, &name, config)?;
    created(trunk, &q);
    for pr in prs {
        match diffbase::add(env, &Queue::open(trunk, &name)?, &pr) {
            Ok(report) => print_report(&name, &report),
            Err(e) => eprintln!("not building on {pr}: {e}; add it later with `choros queue base add {name} {pr}`"),
        }
    }
    print_diffbase(&status::queue_status(trunk, &name)?);
    Ok(())
}

/// Say what a new queue takes, and what pushing its branches will set off.
fn created(trunk: &Path, q: &Queue) {
    let name = &q.name;
    match &q.config.scope {
        Scope::Trunk => eprintln!("created queue {name}; bind a workspace's repos with `choros repo bind REPO {name}`"),
        scope => eprintln!("created queue {name}; workspaces in {} land into it", scope),
    }
    if !q.config.push.private_sets {
        return;
    }
    let noisy: Vec<String> = choros_core::registry::scan(trunk)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| queue::push_workflows(trunk, r))
        .collect();
    if !noisy.is_empty() {
        eprintln!(
            "note: {} {} `on: push` workflows; they will run on every re-sync of a queued branch. \
             Set [push] private_sets = false in its queue.toml to keep queued branches local.",
            noisy.join(", "),
            if noisy.len() == 1 { "has" } else { "have" }
        );
    }
}

/// Ask until `parse` takes the answer; an empty one takes `default`.
fn question<T>(prompt: &str, default: Option<&str>, parse: impl Fn(&str) -> Result<T>) -> Result<T> {
    let shown = default.map(|d| format!(" ({d})")).unwrap_or_default();
    loop {
        let answer = read_answer(&format!("{prompt}{shown}: "))?
            .ok_or_else(|| eyre!("no answer to `{prompt}`"))?;
        let answer = match (answer.as_str(), default) {
            ("", Some(d)) => d,
            ("", None) => continue,
            (a, _) => a,
        };
        match parse(answer) {
            Ok(v) => return Ok(v),
            Err(e) => eprintln!("  {e}"),
        }
    }
}

fn yes_no(prompt: &str, default: bool) -> Result<bool> {
    question(&format!("{prompt}?"), Some(if default { "yes" } else { "no" }), |a| {
        match a.to_lowercase().as_str() {
            "y" | "yes" => Ok(true),
            "n" | "no" => Ok(false),
            _ => Err(eyre!("answer yes or no")),
        }
    })
}

/// One line per queue: its scope, repos, open sets and diffbase.
fn print_queues(trunk: &Path, names: &[String]) -> Result<()> {
    if names.is_empty() {
        println!("no landing queues here");
        return Ok(());
    }
    let mut rows = vec![["QUEUE", "SCOPE", "REPOS", "OPEN", "BUILDS ON"].map(String::from)];
    let or_dash = |v: Vec<String>| if v.is_empty() { "-".to_string() } else { v.join(", ") };
    for name in names {
        let q = Queue::open(trunk, name)?;
        let st = q.read_state()?;
        let open = st.sets.values().filter(|s| s.is_open()).count();
        rows.push([
            name.clone(),
            q.config.scope.to_string(),
            or_dash(st.repos.keys().cloned().collect()),
            open.to_string(),
            or_dash(q.config.diffbase.clone()),
        ]);
    }
    let widths: Vec<usize> = (0..5).map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0)).collect();
    for row in &rows {
        let cells: Vec<String> = row.iter().zip(&widths).map(|(cell, w)| format!("{cell:<w$}")).collect();
        println!("{}", cells.join("  ").trim_end());
    }
    Ok(())
}

/// The PRs a queue builds on, and why it's parked on them if it is.
fn print_diffbase(q: &status::QueueStatus) {
    if q.diffbase.is_empty() {
        return;
    }
    let prs: Vec<String> = q
        .diffbase
        .iter()
        .map(|d| match d.state {
            "closed" => format!("{} (closed, left out until reopened)", d.pr),
            state => format!("{} ({state})", d.pr),
        })
        .collect();
    println!("  diffbase: {}", prs.join(", "));
    match &q.diffbase_park {
        Some(p) => {
            if let Some(c) = &p.conflict {
                let mut onto = vec!["main".to_string()];
                onto.extend(c.onto.iter().cloned());
                println!(
                    "  ! parked: {} conflicts with {} in {}; `choros queue resolve {}`",
                    p.pr,
                    onto.join(" + "),
                    c.files.join(", "),
                    q.name
                );
            }
        }
        None if q.diffbase.iter().any(|d| d.state == "open" || d.state == "unseen") => {
            println!("  (no PR opens here until the open ones merge)");
        }
        None => {}
    }
}

/// Where a dropped set's commits went.
pub fn dropped_note(d: &admin::Dropped) -> Option<String> {
    d.returned_to.as_ref().map(|at| {
        format!(
            "its commits go back to {}: its next land or `choros repo sync` brings them back, unlanded",
            at.display()
        )
    })
}

fn print_report(name: &str, r: &PassReport) {
    let list = |v: &[u32]| v.iter().map(|n| format!("landing-{n}")).collect::<Vec<_>>().join(", ");
    for (what, v) in [
        ("merged", &r.merged),
        ("closed", &r.closed),
        ("re-synced", &r.resynced),
        ("took main in", &r.updated_public),
        ("opened PRs for", &r.opened),
        ("opened stacked PRs for", &r.stacked),
        ("took GitHub's rebase of", &r.adopted),
        ("folded into the set below, as they were left empty,", &r.folded),
        ("left for GitHub's Rebase stack, as the set below moved,", &r.behind_in_stack),
        ("found everything already on main, so no PR, for", &r.already_on_main),
        ("parked", &r.parked),
    ] {
        if !v.is_empty() {
            eprintln!("{name}: {what} {}", list(v));
        }
    }
    if r.diffbase_parked {
        eprintln!("{name}: parked on its diffbase; nothing else moved");
    }
    for e in &r.errors {
        eprintln!("{name}: {e}");
    }
}

const LANDING_USAGE: &str = "choros landing show N [--queue Q] | landing open N [--queue Q] [--session ID] \
     | landing path N [--queue Q] | landing log N [--queue Q] | landing deps N SET,…|none [--unpublish] [--queue Q]";

pub fn run_landing(args: Vec<String>) -> Result<()> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let (verb, n, deps, rest) = match a.as_slice() {
        [verb @ ("show" | "open" | "path" | "log"), n, rest @ ..] => (*verb, set_number(n)?, None, rest),
        ["deps", n, deps, rest @ ..] if !deps.is_empty() && !deps.starts_with("--") => ("deps", set_number(n)?, Some(parse_deps(deps)?), rest),
        _ => usage(LANDING_USAGE),
    };
    let open = verb == "open";
    let trunk = trunk_here()?;
    let mut queue = None;
    let mut session = None;
    let mut unpublish = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--unpublish" if deps.is_some() => {
                unpublish = true;
                i += 1;
                continue;
            }
            "--queue" => queue = rest.get(i + 1).map(|s| s.to_string()),
            "--session" if open => session = rest.get(i + 1).map(|s| s.to_string()),
            other => return Err(eyre!("unknown option {other}")),
        }
        i += 2;
    }
    let queue = match queue {
        Some(q) => q,
        None => match visible_here(&trunk)?.as_slice() {
            [only] => only.clone(),
            _ => return Err(eyre!("which queue? pass --queue")),
        },
    };
    match verb {
        "path" => return print_path(&trunk, &queue, n),
        "log" => return print_log(&trunk, &queue, n),
        "show" => return print_set(&trunk, &queue, n),
        _ => {}
    }
    let q = Queue::open(&trunk, &queue)?;
    if let Some(deps) = deps {
        let tools = Tools::for_trunk(&trunk);
        let pr = q.read_state()?.sets.get(&n).and_then(|s| s.pr.clone());
        let report = admin::set_deps(&tools.env(), &q, n, deps, unpublish)?;
        if let Some(pr) = pr {
            println!("{queue}: closed landing-{n}'s PR {}; a new one opens when it may, naming it", pr.url);
        }
        let names: Vec<String> = q.read_state()?.sets[&n]
            .deps
            .iter()
            .map(|d| match d {
                Dep::Set(m) => format!("landing-{m}"),
                Dep::Cross { queue, n } => format!("{queue}/landing-{n}"),
            })
            .collect();
        match names.as_slice() {
            [] => println!("{queue}: landing-{n} now waits on nothing"),
            _ => println!("{queue}: landing-{n} now waits on {}", names.join(", ")),
        }
        print_report(&queue, &report);
        return Ok(());
    }
    let (dir, fork) = admin::landing_session(&q, n, session.as_deref())?;
    let mut cmd = Command::new("claude");
    cmd.current_dir(&dir);
    if let Some(f) = &fork {
        cmd.args(["--resume", f]);
    }
    eprintln!("opening {} {}", dir.display(), fork.as_deref().unwrap_or("(new session)"));
    let status = cmd.status()?;
    if !status.success() {
        return Err(eyre!("claude exited with {status}"));
    }
    Ok(())
}

fn print_set(trunk: &Path, queue: &str, n: u32) -> Result<()> {
    let status = status::queue_status(trunk, queue)?;
    let s = status.sets.iter().find(|s| s.n == n).ok_or_else(|| eyre!("{queue} has no landing-{n}"))?;
    let title = s.pr_title.as_deref().or(s.title.as_deref()).unwrap_or("");
    println!("{queue}/landing-{n}  {}  {title}", s.state);
    let mut rows = vec![("repo", s.repo.clone()), ("branch", s.branch.clone())];
    if let Some(pr) = &s.pr {
        let review = s.review.as_ref().map_or(String::new(), |r| {
            [(r.draft, " draft"), (r.unanswered, " unanswered"), (r.approved, " approved")]
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, word)| *word)
                .collect()
        });
        rows.push(("pr", format!("{}{review}", pr.url)));
    }
    if let Some(p) = s.priority {
        rows.push(("priority", format!("p{p}")));
    }
    if !s.labels.is_empty() {
        rows.push(("labels", s.labels.join(", ")));
    }
    if s.state != "merged" && !s.deps.is_empty() {
        rows.push(("after", s.deps.join(", ")));
    }
    let folder = Queue::open(trunk, queue)?.landing_dir(n).join(&s.repo);
    if folder.exists() {
        rows.push(("folder", folder.display().to_string()));
    }
    for (name, value) in rows {
        println!("  {:<10}{value}", format!("{name}:"));
    }
    for note in set_notes(s) {
        println!("  {note}");
    }
    // `landing show` draws no graph, so it gives every reason.
    if let Some(w) = s.waiting.as_ref().filter(|w| w.shown_by_the_graph()) {
        println!("  {w}");
    }
    for note in queue_notes(&status) {
        println!("  {note}");
    }
    Ok(())
}

/// `choros hook`: the workspace's land hook, shown or set.
pub fn run_hook(args: Vec<String>) -> Result<()> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let (_, ws) = choros::find_workspace(&std::env::current_dir()?)?;
    let mut landing = choros_land::workspace::read(&ws)?;
    match a.as_slice() {
        [] => match &landing.land_hook {
            Some(command) => println!("land: {command}"),
            None => println!("no land hook"),
        },
        ["land", _] if landing.landing.is_some() => {
            return Err(eyre!("a landing folder isn't landed from, so it runs no land hook"));
        }
        ["land", command] => {
            landing.land_hook = (*command != "none").then(|| command.to_string());
            choros_land::workspace::write(&ws, &landing)?;
            match &landing.land_hook {
                Some(command) => eprintln!("each land from {} runs `{command} before`, then `{command} after`", ws.display()),
                None => eprintln!("lands from {} run no hook", ws.display()),
            }
        }
        _ => usage("choros hook [land COMMAND|none]"),
    }
    Ok(())
}

/// Each change made to landing-`n`, by a land or on its branch, and how
/// often the queue has since moved it.
fn print_log(trunk: &Path, queue: &str, n: u32) -> Result<()> {
    let q = Queue::open(trunk, queue)?;
    let st = q.read_state()?;
    let set = st.sets.get(&n).ok_or_else(|| eyre!("{queue} has no landing-{n}"))?;
    let history = q.history(n)?;
    if history.changes.is_empty() {
        println!("landing-{n} landed before its changes were kept");
        return Ok(());
    }
    let git = q.git(set.repo());
    let rows: Vec<[String; 3]> = history
        .changes
        .iter()
        .map(|c| {
            let by = match c.who.as_slice() {
                [] => c.by.as_str().to_string(),
                who => format!("{} by {}", c.by.as_str(), who.join(", ")),
            };
            // A push is told by what it added to the set as it then sat.
            // Commits from before they were held by a ref may be gone.
            let sat = history.placements.iter().rfind(|p| p.rev < c.rev);
            let commits = match (c.by, sat) {
                (ChangeBy::Pushed, Some(p)) => git.commits(&p.tip, &c.tip).map(|cs| format!("+{}", count(cs.len(), "commit"))),
                _ => git.commits(&c.base, &c.tip).map(|cs| count(cs.len(), "commit")),
            }
            .unwrap_or_default();
            let moved = match history.placements.iter().filter(|p| p.rev == c.rev).count() {
                0 | 1 => String::new(),
                placed => format!("moved {}", count(placed - 1, "time")),
            };
            [by, commits, moved]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    println!("landing-{n}, {}:", set.status);
    for (c, [by, commits, moved]) in history.changes.iter().zip(&rows) {
        let row = format!("  {}  {by:<w0$}  {commits:<w1$}  {moved}", c.rev, w0 = width(0), w1 = width(1));
        println!("{}", row.trim_end());
    }
    // Conflicts settled in the commits the queue made to put it where it
    // sits: those of its own replay, and the merges that built its base.
    let mut made = vec![set.tip.clone()];
    let below: Vec<&String> = set.base.main.iter().chain(set.base.deps.iter().map(|(_, tip)| tip)).collect();
    let below = if below.is_empty() { vec![&set.base_sha] } else { below };
    made.extend(below.iter().map(|b| format!("^{b}")));
    let mut args = vec!["rev-list"];
    args.extend(made.iter().map(String::as_str));
    let made: Vec<String> = git.run(&args).unwrap_or_default().lines().map(str::to_string).collect();
    let settled = q.settled_in(set.repo(), &made)?;
    if !settled.is_empty() {
        println!("  conflicts settled where it sits:");
        let width = settled.iter().map(|m| m.path.chars().count()).max().unwrap_or(0);
        for m in settled {
            let by = match &m.by {
                By::Agent => "by the agent".to_string(),
                By::Hand => "by hand".to_string(),
                By::Rerere => "as git had it settled before".to_string(),
                By::Union => "both sides' lines kept".to_string(),
                By::Regenerate(command) => format!("made again by `{command}`"),
                By::Mergiraf(tool) => format!("by {tool}"),
            };
            let again = if m.remembered && m.by != By::Rerere { ", as settled before" } else { "" };
            println!("    {:<width$}  {by}{again}", m.path);
        }
    }
    Ok(())
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The unmerged sets landing-`n` waits on, round by round: the first round
/// can be reviewed and merged now, each next one once those before it have.
fn print_path(trunk: &Path, queue: &str, n: u32) -> Result<()> {
    let st = Queue::open(trunk, queue)?.read_state()?;
    match st.sets.get(&n).map(|s| &s.status) {
        None | Some(choros_land::state::SetStatus::Dropped) => return Err(eyre!("{queue} has no landing-{n}")),
        Some(choros_land::state::SetStatus::Merged) => {
            println!("landing-{n} has merged");
            return Ok(());
        }
        _ => {}
    }
    let rounds = choros_land::graph::rounds_before(&st, n);
    let report = status::queue_status(trunk, queue)?;
    let lines: BTreeMap<u32, &status::SetLine> = report.sets.iter().map(|s| (s.n, s)).collect();
    let ahead: Vec<u32> = rounds.iter().flatten().copied().collect();
    // Sets in other queues get no round of their own: they're named on the
    // rows that wait on them, until they merge.
    let waits_on = |s: &status::SetLine| -> Vec<String> {
        s.deps
            .iter()
            .filter(|d| match d.split_once('/') {
                None => d.strip_prefix("landing-").and_then(|d| d.parse().ok()).is_some_and(|d| ahead.contains(&d)),
                Some((other, m)) => m
                    .strip_prefix("landing-")
                    .and_then(|m| m.parse().ok())
                    .is_some_and(|m| !queue::merged_in(trunk, other, m)),
            })
            .cloned()
            .collect()
    };
    let shown: Vec<u32> = ahead.iter().chain([&n]).copied().filter(|m| lines.contains_key(m)).collect();
    let elsewhere = shown.iter().flat_map(|m| waits_on(lines[m])).filter(|d| d.contains('/')).count();
    let other = match elsewhere {
        0 => String::new(),
        1 => ", and 1 in another queue".into(),
        e => format!(", and {e} in other queues"),
    };
    match (ahead.len(), rounds.len()) {
        (0, _) if elsewhere == 0 => println!("landing-{n} waits on no unmerged set"),
        (0, _) => println!("landing-{n} waits on no unmerged set in {queue}{other}:"),
        (1, _) => println!("landing-{n} waits on 1 set{other}:"),
        (sets, r) => println!("landing-{n} waits on {sets} sets, in {r} round{}{other}:", if r == 1 { "" } else { "s" }),
    }
    let width = shown.iter().map(|m| format!("landing-{m}").len()).max().unwrap_or(0);
    let state_width = shown.iter().map(|m| lines[m].state.len()).max().unwrap_or(0);
    let round_width = rounds.len().to_string().len();
    let columns = columns();
    let row = |label: String, m: u32| {
        // Dropped between the two reads of the queue's state.
        let Some(s) = lines.get(&m) else { return };
        let head = format!("  {label:>round_width$}  {:<width$}  {:<state_width$}  ", format!("landing-{m}"), s.state);
        println!("{}", set_line(s, &head, columns));
        let on = waits_on(s);
        let under = " ".repeat(round_width + 4);
        let notes = (!on.is_empty()).then(|| format!("after {}", on.join(", "))).into_iter().chain(set_notes(s));
        for note in notes {
            let note = format!("{under}{note}");
            println!("{}", columns.map_or(note.clone(), |c| ellipsize(&note, c)));
        }
    };
    for (i, round) in rounds.iter().enumerate() {
        for (j, m) in round.iter().enumerate() {
            row(if j == 0 { (i + 1).to_string() } else { String::new() }, *m);
        }
    }
    row("→".into(), n);
    Ok(())
}

/// Asks on every conflict, as a/b/c — unless a choice was given up front.
#[derive(Default)]
struct Interactive {
    preset: Option<char>,
}

fn ask(prompt: &str) -> Result<String> {
    Ok(read_answer(prompt)?.unwrap_or_default().to_lowercase())
}

/// The trimmed line typed after `prompt`; `None` once stdin has closed.
fn read_answer(prompt: &str) -> Result<Option<String>> {
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_string()))
}

impl ConflictHandler for Interactive {
    fn resolve(&mut self, c: &Conflict) -> Result<Handled> {
        eprintln!("\nconflict in {} while {}:", c.queue, c.operation);
        for f in &c.files {
            eprintln!("    {f}");
        }
        if !c.recorded.is_empty() {
            eprintln!("({} earlier resolution(s) of these files will be shown to the agent)", c.recorded.len());
        }
        let choice = match self.preset {
            Some(p) => p,
            None => ask(
                "  a) trust the agent and push\n  b) agent resolves, show me the diff first\n  c) I'll drive (opens Claude Code here)\n  s) skip: leave it parked\n> ",
            )?
            .chars()
            .next()
            .unwrap_or('s'),
        };
        // A fix is the agent's unless a person took over the session.
        let resolved = |s: AgentSlot, by: By| Handled::Resolved { session: Some(s), by };
        match choice {
            'a' => Ok(resolved(c.agent.resolve(&c.brief())?, By::Agent)),
            'b' => {
                let session = c.agent.resolve(&c.brief())?;
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(c.dir)
                    .args(["--no-pager", "diff", "--cached"])
                    .status();
                match ask("push this resolution? [y] push / [i] intervene / [s] skip > ")?.as_str() {
                    "y" | "" => Ok(resolved(session, By::Agent)),
                    "i" => {
                        // The agent's run made the session, even one it was
                        // told to create: drive it as a resume.
                        let existing = AgentSlot {
                            fresh: false,
                            ..session.clone()
                        };
                        let mut brief = c.brief();
                        brief.session = &existing;
                        drive(&brief).map(|_| resolved(session, By::Hand))
                    }
                    _ => Ok(Handled::Declined),
                }
            }
            'c' => drive(&c.brief()).map(|s| resolved(s, By::Hand)),
            _ => Ok(Handled::Declined),
        }
    }
}

/// Open Claude Code on the resync agent's session in the sync clone, with the
/// conflict in progress, and let the user drive.
fn drive(brief: &ConflictBrief) -> Result<AgentSlot> {
    let mut cmd = agent::claude_on(Path::new("claude"), brief, brief.session);
    cmd.args(["--model", brief.model]).args(agent::TOOL_ARGS);
    cmd.arg(agent::driven_prompt_arg(brief)?);
    cmd.status()?;
    Ok(brief.session.clone())
}

/// `choros repo bind REPO QUEUE|none`: where this workspace lands `repo`.
pub fn run_repo_bind(env: &Env, repo: &str, queue: &str) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let (_, ws) = choros::find_workspace(&cwd)?;
    let queue = (queue != "none").then_some(queue);
    land::bind(env, &ws, repo, queue)?;
    match queue {
        Some(q) => eprintln!("{repo} now lands into {q}"),
        None => eprintln!("{repo} now lands straight to main"),
    }
    Ok(())
}

pub fn run_repo_bind_here(repo: &str, queue: &str) -> Result<()> {
    let trunk = trunk_here()?;
    let tools = Tools::for_trunk(&trunk);
    run_repo_bind(&tools.env(), repo, queue)
}

/// Bind a just-created workspace's repo to a queue (the `work` picker's `b`,
/// or its branch-space's default).
pub fn bind_new(ws: &Path, repo: &str, queue: Option<&str>) -> Result<()> {
    let trunk = space::find_trunk(ws).ok_or_else(|| eyre!("{} is not under a choros trunk", ws.display()))?;
    let tools = Tools::for_trunk(&trunk);
    land::bind(&tools.env(), ws, repo, queue)
}

/// `choros events [--since N] [--follow]`: the trunk's event log, a line of
/// JSON each (see `choros_land::events`).
pub fn run_events(args: Vec<String>) -> Result<()> {
    use std::io::Write;
    const USAGE: &str = "choros events [--since N] [--follow]";
    let (mut since, mut follow) = (0i64, false);
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--follow" => follow = true,
            "--since" => match args.next().and_then(|n| n.parse().ok()) {
                Some(n) => since = n,
                None => usage(USAGE),
            },
            _ => usage(USAGE),
        }
    }
    let trunk = choros_core::space::find_trunk(&std::env::current_dir()?)
        .ok_or_else(|| eyre!("not under a choros trunk (no .choros-config above here)"))?;
    let mut out = std::io::stdout().lock();
    let reader = std::os::unix::process::parent_id();
    loop {
        for (seq, line) in choros_land::events::since(&trunk, since)? {
            // Whoever was reading has gone.
            if writeln!(out, "{line}").is_err() {
                return Ok(());
            }
            since = seq;
        }
        // With nothing to write, a reader that has gone would never be
        // noticed by its closed pipe.
        if out.flush().is_err() || !follow || std::os::unix::process::parent_id() != reader {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}
