//! The branches pane's Worktrees tab: listing, opening and removing; and
//! checking out a branch another worktree has, which opens that worktree.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tt_git_testkit::{Sandbox, TestDriver};
use tt_git_tui::modal::Modal;
use tt_git_tui::panes::{BranchTab, PaneId};
use tt_git_tui::{Action, Config};

/// main, plus `.worktrees/side` (branch side, one commit main doesn't
/// have and one untracked file) and `.worktrees/review` (detached, locked).
fn repo_with_worktrees() -> Sandbox {
    let sb = Sandbox::new();
    sb.commit("base");
    let side = add_worktree(&sb, "side", &["-b", "side"]);
    let side = side.to_str().unwrap();
    sb.git(&["-C", side, "commit", "-q", "--allow-empty", "-m", "side work"]);
    std::fs::write(sb.path().join(".worktrees/side/wip.txt"), "wip\n").unwrap();
    let review = add_worktree(&sb, "review", &["--detach"]);
    sb.git(&["worktree", "lock", "--reason", "reviewing", review.to_str().unwrap()]);
    sb
}

fn add_worktree(sb: &Sandbox, name: &str, how: &[&str]) -> PathBuf {
    let path = sb.path().join(".worktrees").join(name);
    let mut args = vec!["worktree", "add", "-q"];
    args.extend(how);
    args.extend([path.to_str().unwrap(), "main"]);
    sb.git(&args);
    // Like tt-git's own worktrees, out of the main one's status.
    std::fs::write(sb.path().join(".git/info/exclude"), "/.worktrees/\n").unwrap();
    path
}

/// Opens the branches pane on its Worktrees tab.
fn on_worktrees_tab(sb: &Sandbox) -> TestDriver {
    let mut t = TestDriver::new(sb);
    // From the first tab, back one wraps round to the last: Worktrees.
    t.press("3").press("[");
    t.wait_idle();
    assert_eq!(t.app().branches().tab(), BranchTab::Worktrees);
    t
}

fn select(t: &mut TestDriver, name: &str) {
    let lines = t.pane_lines(PaneId::Branches);
    let row = lines
        .iter()
        .position(|l| l.contains(name))
        .unwrap_or_else(|| panic!("no {name} row:\n{}", lines.join("\n")));
    t.press("g");
    for _ in 0..row {
        t.press("j");
    }
}

fn same(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
}

#[test]
fn lists_every_worktree_with_its_state() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    assert!(
        t.pane_title(PaneId::Branches).contains("Worktrees 3"),
        "{}",
        t.pane_title(PaneId::Branches)
    );
    // Sizes depend on git's own files, so the real ones are swapped for fixed ones.
    let sizes = [1024 * 1024 + 512 * 1024, 2048, 512];
    let paths: Vec<PathBuf> = t.app().branches().worktrees().iter().map(|w| w.path.clone()).collect();
    for (path, size) in paths.into_iter().zip(sizes) {
        t.app_mut().update(Action::WorktreeSize(path, Ok(size)));
    }
    t.render();
    insta::assert_snapshot!(t.pane_lines(PaneId::Branches)[..3].join("\n"));
    assert!(t.screen().contains("total 1.5 MB"), "{}", t.screen());
    assert!(t.screen().contains("enter open"), "the help bar shows the tab's keys");
}

#[test]
fn measures_each_worktree_and_the_total() {
    let sb = repo_with_worktrees();
    std::fs::write(sb.path().join(".worktrees/side/big.bin"), vec![0u8; 3 * 1024 * 1024]).unwrap();
    let t = on_worktrees_tab(&sb);
    let lines = t.pane_lines(PaneId::Branches);
    let side = lines.iter().find(|l| l.contains(".worktrees/side")).unwrap();
    assert!(side.trim_end().ends_with("3.0 MB"), "{}", lines.join("\n"));
    // The main worktree's size leaves out the worktrees inside it, so the
    // total counts big.bin once.
    assert!(!lines[0].contains(" MB"), "{}", lines.join("\n"));
    assert!(t.screen().contains("total 3.0 MB"), "{}", t.screen());
}

#[test]
fn tab_shows_only_with_linked_worktrees() {
    let sb = Sandbox::new();
    sb.commit("base");
    let mut t = TestDriver::new(&sb);
    t.press("3");
    assert!(!t.pane_title(PaneId::Branches).contains("Worktrees"));
    add_worktree(&sb, "side", &["-b", "side"]);
    t.press("ctrl+r");
    t.wait_idle();
    assert!(t.pane_title(PaneId::Branches).contains("Worktrees 2"));
}

#[test]
fn enter_opens_another_worktree() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    t.press("enter");
    assert!(t.app().reopen().is_none(), "the current one isn't reopened");
    assert!(
        t.app()
            .notice()
            .unwrap_or_default()
            .contains("already in this worktree")
    );

    select(&mut t, ".worktrees/side");
    t.press("enter");
    let repo = t.app().reopen().expect("asked to open the worktree");
    assert!(same(repo.root(), &sb.path().join(".worktrees/side")));
    assert!(t.app().should_quit(), "quits so the caller can open it");
}

/// The commit in the graph with `summary`, selected.
fn select_commit(t: &mut TestDriver, summary: &str) {
    let idx = t
        .app()
        .graph()
        .commits()
        .iter()
        .position(|c| &*c.summary == summary)
        .unwrap();
    t.press("1").press("g");
    for _ in 0..idx {
        t.press("j");
    }
}

#[test]
fn checking_out_a_branch_another_worktree_has_opens_it() {
    let sb = repo_with_worktrees();
    let mut t = TestDriver::new(&sb);
    t.press("3");
    select(&mut t, "side");
    t.press("enter");
    let repo = t.app().reopen().expect("asked to open the worktree");
    assert!(same(repo.root(), &sb.path().join(".worktrees/side")));
    assert!(t.app().should_quit(), "quits so the caller can open it");
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert_eq!(notice, "side is checked out in .worktrees/side; opening it…");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert_eq!(sb.current_branch(), "main", "no checkout ran here");
}

#[test]
fn the_graph_opens_the_worktree_without_asking_to_stash() {
    let sb = repo_with_worktrees();
    sb.write(
        "local.txt",
        "local
",
    );
    let mut t = TestDriver::new(&sb);
    select_commit(&mut t, "side work");
    t.press("o");
    assert!(t.app().modal().is_none(), "nothing to stash: {:?}", t.app().modal());
    let repo = t.app().reopen().expect("asked to open the worktree");
    assert!(same(repo.root(), &sb.path().join(".worktrees/side")));
    assert!(sb.path().join("local.txt").exists());
}

#[test]
fn checking_out_the_branch_left_behind_goes_back() {
    let sb = repo_with_worktrees();
    let side = sb.path().join(".worktrees/side");
    let mut t = TestDriver::at(Config::default(), &sb, &side, 120, 30);
    t.press("3");
    select(&mut t, "main");
    t.press("enter");
    let repo = t.app().reopen().expect("asked to open main");
    assert!(same(repo.root(), sb.path()));
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert_eq!(notice, "main is checked out in ../..; opening it…");
}

#[test]
fn a_worktree_whose_folder_is_gone_is_not_opened() {
    let sb = repo_with_worktrees();
    std::fs::remove_dir_all(sb.path().join(".worktrees/side")).unwrap();
    let mut t = TestDriver::new(&sb);
    t.press("3");
    select(&mut t, "side");
    t.press("enter");
    assert!(t.app().reopen().is_none());
    assert!(!t.app().should_quit());
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert!(notice.contains("whose folder is gone"), "{notice}");
}

#[test]
fn remove_a_clean_worktree_after_asking() {
    let sb = repo_with_worktrees();
    let clean = add_worktree(&sb, "clean", &["-b", "clean"]);
    let mut t = on_worktrees_tab(&sb);
    t.press("ctrl+r");
    t.wait_idle();
    select(&mut t, ".worktrees/clean");
    t.press("d");
    let Some(Modal::Confirm { message, .. }) = t.app().modal() else {
        panic!("no confirmation: {:?}", t.app().modal());
    };
    assert!(message.contains("Remove worktree .worktrees/clean?"), "{message}");
    assert!(message.contains("Branch clean stays"), "{message}");
    t.press("y");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert!(!clean.exists());
    assert_eq!(sb.rev_parse("clean"), sb.rev_parse("main"), "the branch stays");
    assert_eq!(t.app().branches().worktrees().len(), 3);
    assert!(
        t.app()
            .notice()
            .unwrap_or_default()
            .contains("remove worktree .worktrees/clean")
    );
}

#[test]
fn removing_a_worktree_with_changes_asks_again_before_forcing() {
    let sb = repo_with_worktrees();
    let side = sb.path().join(".worktrees/side");
    let mut t = on_worktrees_tab(&sb);
    select(&mut t, ".worktrees/side");
    t.press("d").press("y");
    let Some(Modal::Confirm { title, message, .. }) = t.app().modal() else {
        panic!("no second confirmation: {:?} {:?}", t.app().modal(), t.app().error());
    };
    assert_eq!(title, "Uncommitted changes");
    assert!(message.contains("--force"), "{message}");
    assert!(side.join("wip.txt").is_file(), "nothing deleted yet");

    // No keeps it.
    t.press("n");
    assert!(side.join("wip.txt").is_file());

    t.press("d").press("y").press("y");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert!(!side.exists());
    assert!(
        t.app()
            .notice()
            .unwrap_or_default()
            .contains("force-remove worktree .worktrees/side")
    );
}

#[cfg(windows)]
#[test]
fn removing_a_worktree_in_use_says_so_and_keeps_it() {
    let sb = repo_with_worktrees();
    let held = add_worktree(&sb, "held", &["-b", "held"]);
    let mut t = on_worktrees_tab(&sb);
    t.press("ctrl+r");
    t.wait_idle();
    select(&mut t, ".worktrees/held");

    let mut holder = std::process::Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .current_dir(&held)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Once it has printed something, it really is in the folder.
    let mut ready = [0; 1];
    std::io::Read::read_exact(holder.stdout.as_mut().unwrap(), &mut ready).unwrap();
    t.press("d").press("y");
    let error = t.app().error().unwrap_or_default().to_string();
    holder.kill().unwrap();
    holder.wait().unwrap();

    assert!(error.contains("is in use"), "{error}");
    assert!(error.contains("Nothing was removed"), "{error}");
    assert!(held.join(".git").exists(), "nothing was deleted");
    assert_eq!(t.app().branches().worktrees().len(), 4, "still listed");
}

#[test]
fn refuses_to_remove_the_main_current_or_a_locked_worktree() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    t.press("d");
    assert!(t.app().modal().is_none());
    assert!(t.app().notice().unwrap_or_default().contains("main worktree"));

    select(&mut t, ".worktrees/review");
    t.press("d");
    assert!(t.app().modal().is_none());
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert!(notice.contains("locked (reviewing)"), "{notice}");
    assert!(sb.path().join(".worktrees/review").exists());
}

#[test]
fn refuses_to_remove_the_worktree_tt_git_runs_in() {
    let sb = repo_with_worktrees();
    let side = sb.path().join(".worktrees/side");
    let mut t = TestDriver::at(Config::default(), &sb, &side, 120, 30);
    t.press("3").press("[");
    t.wait_idle();
    // Paths are given from the worktree tt-git runs in.
    let lines = t.pane_lines(PaneId::Branches);
    assert!(lines[0].starts_with("  ../.. "), "{}", lines.join("\n"));
    assert!(lines[1].starts_with("  ../review "), "{}", lines.join("\n"));
    assert!(lines[2].starts_with("* . "), "{}", lines.join("\n"));

    select(&mut t, "* . ");
    t.press("d");
    assert!(t.app().modal().is_none());
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert!(notice.contains("running in this worktree"), "{notice}");
    assert!(side.exists());

    // Opening the main worktree from here works too.
    t.press("g").press("enter");
    let repo = t.app().reopen().expect("asked to open main");
    assert!(same(repo.root(), sb.path()));
}

#[test]
fn n_makes_a_new_worktree_from_the_selected_one() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    select(&mut t, ".worktrees/side");
    t.press("n");
    assert!(t.screen().contains("New branch from side"), "{}", t.screen());
    assert!(
        t.screen().contains("checked out in .worktrees/<name>"),
        "{}",
        t.screen()
    );
    t.type_text("next").press("enter");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert!(sb.path().join(".worktrees/next").is_dir());
    assert_eq!(t.app().branches().worktrees().len(), 4);
}

#[test]
fn m_merges_the_worktrees_branch_after_asking() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    // The worktree tt-git runs in is the current branch.
    t.press("M");
    assert!(t.app().modal().is_none());
    let notice = t.app().notice().unwrap_or_default().to_string();
    assert!(notice.contains("checked-out branch"), "{notice}");

    select(&mut t, ".worktrees/side");
    t.press("M");
    let Some(Modal::Confirm { message, .. }) = t.app().modal() else {
        panic!("no confirmation: {:?}", t.app().modal());
    };
    assert_eq!(message, "Merge side into the current branch?");
    t.press("y");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert_eq!(sb.rev_parse("main"), sb.rev_parse("side"), "main has side's commit");
    assert_eq!(sb.current_branch(), "main");
}

#[test]
fn m_on_a_detached_worktree_merges_its_commit() {
    let sb = repo_with_worktrees();
    let review = sb.path().join(".worktrees/review");
    sb.git(&[
        "-C",
        review.to_str().unwrap(),
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "review work",
    ]);
    let head = sb.git(&["-C", review.to_str().unwrap(), "rev-parse", "HEAD"]);
    let head = head.trim();
    let mut t = on_worktrees_tab(&sb);
    select(&mut t, ".worktrees/review");
    t.press("M");
    let Some(Modal::Confirm { message, .. }) = t.app().modal() else {
        panic!("no confirmation: {:?}", t.app().modal());
    };
    assert_eq!(*message, format!("Merge {} into the current branch?", &head[..7]));
    t.press("y");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert_eq!(sb.rev_parse("main"), head);
}

#[test]
fn filter_narrows_by_path() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    t.press("/").type_text("rev").press("enter");
    let shown: Vec<_> = t.app().branches().visible_worktrees().map(|w| w.path.clone()).collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(same(&shown[0], &sb.path().join(".worktrees/review")));
}

#[test]
fn a_narrow_title_drops_the_other_tabs_counts() {
    let sb = repo_with_worktrees();
    let mut t = TestDriver::with_size(Config::default(), &sb, 110, 30);
    t.press("3").press("[");
    t.wait_idle();
    let title = t.pane_title(PaneId::Branches);
    assert!(
        title.contains("Branches · Tags · Unmerged · Merged · Worktrees 3"),
        "{title}"
    );
}

#[test]
fn c_copies_the_absolute_path() {
    let sb = repo_with_worktrees();
    let mut t = on_worktrees_tab(&sb);
    select(&mut t, ".worktrees/side");
    t.press("c");
    let copied = t.app_mut().take_clipboard().expect("copied");
    assert!(Path::new(&copied).is_absolute(), "{copied}");
    assert!(same(Path::new(&copied), &sb.path().join(".worktrees/side")), "{copied}");
    if cfg!(windows) {
        assert!(!copied.contains('/'), "Windows separators: {copied}");
    }
}

#[test]
fn measures_more_worktrees_than_run_at_once() {
    let sb = repo_with_worktrees();
    for i in 0..5 {
        add_worktree(&sb, &format!("extra{i}"), &["--detach"]);
    }
    let t = on_worktrees_tab(&sb);
    let lines = t.pane_lines(PaneId::Branches);
    assert_eq!(lines.iter().filter(|l| l.contains(".worktrees/")).count(), 7);
    assert!(!lines.iter().any(|l| l.ends_with('…')), "{}", lines.join("\n"));
    assert!(!t.screen().contains("total …"), "{}", t.screen());
}

/// The worktrees listed, as paths relative to the main one (`.`), sorted,
/// with `locked` and `prunable` marks.
fn listed(t: &TestDriver) -> Vec<String> {
    let worktrees = t.app().branches().worktrees();
    let Some(main) = worktrees.iter().find(|w| w.main) else {
        return Vec::new();
    };
    let mut names: Vec<String> = worktrees
        .iter()
        .map(|w| {
            // Both as git prints them, so a deleted folder compares too.
            let mut name = match w.path.strip_prefix(&main.path) {
                Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
                Ok(rel) => rel.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"),
                Err(_) => w.path.display().to_string(),
            };
            if w.locked.is_some() {
                name.push_str(" locked");
            }
            if w.prunable.is_some() {
                name.push_str(" prunable");
            }
            name
        })
        .collect();
    names.sort();
    names
}

/// Waits for the watcher to bring the list to `want`.
fn wait_for_list(t: &mut TestDriver, want: &[&str]) {
    let start = Instant::now();
    loop {
        t.wait_idle();
        let now = listed(t);
        if now == want {
            return;
        }
        assert!(start.elapsed() < WAIT, "still listing {now:?}, not {want:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn worktrees_changed_outside_show_without_a_refresh() {
    let sb = Sandbox::new();
    sb.commit("base");
    let mut t = TestDriver::with_watcher(Config::default(), &sb);
    wait_for_list(&mut t, &["."]);

    add_worktree(&sb, "side", &["-b", "side"]);
    wait_for_list(&mut t, &[".", ".worktrees/side"]);
    add_worktree(&sb, "other", &["--detach"]);
    wait_for_list(&mut t, &[".", ".worktrees/other", ".worktrees/side"]);

    // On the Worktrees tab, a new one is measured too.
    t.press("3").press("[");
    t.wait_idle();
    assert_eq!(t.app().branches().tab(), BranchTab::Worktrees);
    add_worktree(&sb, "third", &["--detach"]);
    wait_for_list(
        &mut t,
        &[".", ".worktrees/other", ".worktrees/side", ".worktrees/third"],
    );
    let start = Instant::now();
    loop {
        let lines = t.pane_lines(PaneId::Branches);
        let third = lines.iter().find(|l| l.contains(".worktrees/third")).unwrap();
        if third.trim_end().ends_with('B') {
            break;
        }
        assert!(start.elapsed() < WAIT, "not measured:\n{}", lines.join("\n"));
        std::thread::sleep(Duration::from_millis(20));
        t.wait_idle();
    }

    sb.git(&["worktree", "remove", ".worktrees/side"]);
    wait_for_list(&mut t, &[".", ".worktrees/other", ".worktrees/third"]);

    sb.git(&["worktree", "move", ".worktrees/other", ".worktrees/moved"]);
    wait_for_list(&mut t, &[".", ".worktrees/moved", ".worktrees/third"]);

    sb.git(&["worktree", "lock", ".worktrees/moved"]);
    wait_for_list(&mut t, &[".", ".worktrees/moved locked", ".worktrees/third"]);
    sb.git(&["worktree", "unlock", ".worktrees/moved"]);
    wait_for_list(&mut t, &[".", ".worktrees/moved", ".worktrees/third"]);

    // Its folder deleted by hand, then pruned.
    std::fs::remove_dir_all(sb.path().join(".worktrees/third")).unwrap();
    wait_for_list(&mut t, &[".", ".worktrees/moved", ".worktrees/third prunable"]);
    sb.git(&["worktree", "prune"]);
    wait_for_list(&mut t, &[".", ".worktrees/moved"]);
}

#[test]
fn worktrees_changed_outside_show_in_a_linked_worktree() {
    let sb = Sandbox::new();
    sb.commit("base");
    let side = add_worktree(&sb, "side", &["-b", "side"]);
    let mut t = TestDriver::with_watcher_at(Config::default(), &sb, &side);
    wait_for_list(&mut t, &[".", ".worktrees/side"]);

    add_worktree(&sb, "other", &["--detach"]);
    wait_for_list(&mut t, &[".", ".worktrees/other", ".worktrees/side"]);
    sb.git(&["worktree", "remove", ".worktrees/other"]);
    wait_for_list(&mut t, &[".", ".worktrees/side"]);

    // So do the refs in the shared git dir, like a branch made in the main one.
    sb.git(&["branch", "made-in-main"]);
    t.wait_until(WAIT, |app| {
        app.branches().entries().iter().any(|b| b.name == "made-in-main")
    });
}
