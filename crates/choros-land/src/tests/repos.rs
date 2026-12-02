use super::*;
use crate::state::SetStatus;

/// A workspace holding two repos lands both from its root: each repo
/// becomes its own landing-set with its own number, built and pushed in that
/// repo, and each repo gets a merge head of its own. A new set depends only
/// on what is queued in its own repo.
#[test]
fn landing_two_repos_makes_a_set_in_each() {
    let w = World::new();
    let lib_origin = w.add_repo("lib");
    choros_core::choros::create(&w.trunk, "ws", &[REPO.to_string(), "lib".to_string()], &()).unwrap();
    let ws = w.trunk.join("ws");
    for repo in [REPO, "lib"] {
        crate::land::bind(&w.env(), &ws, repo, Some(QUEUE)).unwrap();
    }
    w.commit_in(&ws, REPO, "a.txt", "a\n");
    w.commit_in(&ws, "lib", "l.txt", "l\n");

    let req = LandRequest {
        cwd: ws.clone(),
        mode: LandMode::Continue,
        deps: crate::land::Deps::Head,
        force: false,
        title: None,
        body: None,
        labels: Vec::new(),
        priority: None,
        sessions: vec![],
        env_session: None,
        session_process: None,
    };
    let out = w.land_req(&req, None).unwrap();
    let mut landed: Vec<(String, u32)> = out.landed.iter().map(|l| (l.repo.clone(), l.n.unwrap())).collect();
    landed.sort();
    assert_eq!(landed, [(REPO.to_string(), 1), ("lib".to_string(), 2)]);

    let st = w.state();
    assert_eq!(st.sets[&1].repo(), REPO);
    assert_eq!(st.sets[&2].repo(), "lib");
    assert!(st.sets[&2].deps.is_empty(), "nothing queued in lib before it");
    assert_eq!(w.file_at_in("lib", &st.sets[&2].tip, "l.txt").as_deref(), Some("l\n"));
    assert!(w.file_at_in("lib", &st.sets[&2].tip, "a.txt").is_none());
    let lib_mh = &st.repos["lib"].merge_head.as_ref().unwrap().sha;
    assert_eq!(git(&lib_origin, &["rev-parse", "appq/merge-head"]), *lib_mh);
    assert!(st.sets[&1].pr.is_some() && st.sets[&2].pr.is_some(), "both at the front of their repo");

    w.commit_in(&ws, "lib", "m.txt", "m\n");
    let req = LandRequest { cwd: ws.join("lib"), ..req };
    w.land_req(&req, None).unwrap();
    assert_eq!(w.state().sets[&3].deps, [Dep::Set(2)], "only lib's sets");
}

/// A repo only read (no write access to its origin) sits in a workspace bound
/// to the queue beside one that lands. With nothing queued in it, its merge
/// head is main and is never pushed, so the queue moves on: the other repo's
/// set gets its PR.
#[test]
fn a_repo_with_nothing_queued_pushes_no_merge_head() {
    let w = World::new();
    let ro = w.add_repo("ro");
    let hook = ro.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho 'ERROR: Write access to repository not granted.' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    choros_core::choros::create(&w.trunk, "ws", &[REPO.to_string(), "ro".to_string()], &()).unwrap();
    let ws = w.trunk.join("ws");
    for repo in [REPO, "ro"] {
        crate::land::bind(&w.env(), &ws, repo, Some(QUEUE)).unwrap();
    }
    w.commit_in(&ws, REPO, "a.txt", "a\n");
    w.land_plain(&ws).unwrap();
    w.pass();

    assert!(w.state().sets[&1].pr.is_some());
    let refs = git(&ro, &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(refs, "refs/heads/main");
}

/// One repo's origin refuses its merge head. Nothing in the other repo
/// depends on it, so that repo's set still gets its PR, and the refusal is
/// reported for the next pass to try again.
#[test]
fn a_merge_head_one_repo_cannot_push_holds_up_no_other() {
    let w = World::new();
    w.add_repo("lib");
    choros_core::choros::create(&w.trunk, "ws", &[REPO.to_string(), "lib".to_string()], &()).unwrap();
    let ws = w.trunk.join("ws");
    for repo in [REPO, "lib"] {
        crate::land::bind(&w.env(), &ws, repo, Some(QUEUE)).unwrap();
    }
    w.commit_in(&ws, REPO, "a.txt", "a\n");
    w.land_plain(&ws).unwrap();
    let hook = w.origin.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\ngrep -q merge-head && { echo refused >&2; exit 1; }\nexit 0\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    w.push_to_main("m.txt", "m\n");

    w.commit_in(&ws, "lib", "l.txt", "l\n");
    w.land_req(&LandRequest { cwd: ws.join("lib"), ..w.request(&ws, crate::land::Deps::Least) }, None).unwrap();
    let report = w.pass();

    let st = w.state();
    let lib_set = st.sets.values().find(|s| s.repo() == "lib").unwrap();
    assert!(lib_set.pr.is_some(), "{report:?}");
    assert!(report.errors.iter().any(|e| e.starts_with(&format!("{REPO}: pushing"))), "{report:?}");
}

/// A set can wait on one in another repo. It can't build on it, so its base
/// stays its own repo's main, but its PR opens only once the other merges.
#[test]
fn a_dependency_across_repos_orders_the_prs() {
    let w = World::new();
    w.add_repo("lib");
    choros_core::choros::create(&w.trunk, "ws", &[REPO.to_string(), "lib".to_string()], &()).unwrap();
    let ws = w.trunk.join("ws");
    for repo in [REPO, "lib"] {
        crate::land::bind(&w.env(), &ws, repo, Some(QUEUE)).unwrap();
    }
    w.commit_in(&ws, "lib", "api.txt", "api\n");
    let lib_req = LandRequest {
        cwd: ws.join("lib"),
        mode: LandMode::Continue,
        deps: crate::land::Deps::Head,
        force: false,
        title: None,
        body: None,
        labels: Vec::new(),
        priority: None,
        sessions: vec![],
        env_session: None,
        session_process: None,
    };
    crate::land::land(&w.env(), &lib_req, None).unwrap();
    w.commit(&ws, "uses.txt", "uses the api\n");
    w.land_with(&ws, Some(vec![Dep::Set(1)]), None).unwrap();

    let st = w.state();
    assert_eq!(st.sets[&2].deps, [Dep::Set(1)]);
    assert!(st.sets[&2].base.deps.is_empty(), "nothing of lib's in app's base");
    assert!(st.sets[&2].pr.is_none(), "waits for lib's PR");

    w.forge.merge(st.sets[&1].pr.as_ref().unwrap().number, MergeMethod::Merge);
    let report = w.pass();
    assert_eq!(report.opened, [2]);
    assert_eq!(w.state().sets[&1].status, SetStatus::Merged);
}

/// A queue made when a queue held one repo keeps working: its repo, its
/// branch and what it had built are read into the per-repo state.
#[test]
fn a_one_repo_queue_from_before_is_read_into_its_repo() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    let mh = w.state().repos[REPO].merge_head.clone().unwrap();

    let dir = w.queue().dir();
    std::fs::write(
        dir.join("queue.toml"),
        "repo = \"app\"\nmain = \"main\"\nscope = \"trunk\"\n",
    )
    .unwrap();
    let mut state = serde_json::to_value(w.state()).unwrap();
    let repos = state.as_object_mut().unwrap().remove("repos").unwrap();
    state["merge_head"] = repos[REPO]["merge_head"].clone();
    state["resolutions"] = serde_json::json!([]);
    std::fs::remove_file(dir.join("queue.db")).unwrap();
    std::fs::write(dir.join("state.json"), state.to_string()).unwrap();

    let st = w.state();
    assert_eq!(st.repos[REPO].main, "main");
    assert_eq!(st.repos[REPO].merge_head.as_ref().unwrap().sha, mh.sha);
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    assert_eq!(w.state().sets[&2].deps, [Dep::Set(1)]);
}

/// A queue that kept its state in state.json is moved into queue.db whole
/// the next time it is locked. A choros from before the move must stop on
/// what is left in state.json, not read a queue with nothing in it; so must
/// this one, should the database go missing.
#[test]
fn a_queue_kept_in_state_json_moves_into_the_database() {
    let w = World::new();
    let ws = w.workspace("ws");
    w.commit(&ws, "a.txt", "a\n");
    w.land_on_head(&ws).unwrap();
    w.commit(&ws, "b.txt", "b\n");
    w.land_on_head(&ws).unwrap();
    let (dir, config) = (w.queue().dir(), w.queue().config);
    let before = serde_json::to_value(w.state()).unwrap();
    let older_choros_reads = || crate::state::read_state_json(&dir.join("state.json"), &config);
    std::fs::remove_file(dir.join("queue.db")).unwrap();
    std::fs::write(dir.join("state.json"), before.to_string()).unwrap();

    drop(w.queue().lock().unwrap());
    assert_eq!(serde_json::to_value(w.state()).unwrap(), before);
    assert!(older_choros_reads().is_err());

    // A move cut short before it left word in state.json.
    std::fs::remove_file(dir.join("state.json")).unwrap();
    drop(w.queue().lock().unwrap());
    assert!(older_choros_reads().is_err());
    assert_eq!(serde_json::to_value(w.state()).unwrap(), before);

    std::fs::remove_file(dir.join("queue.db")).unwrap();
    assert!(w.queue().read_state().is_err());
    assert!(w.queue().lock().is_err());
}
