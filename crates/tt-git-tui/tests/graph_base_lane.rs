use tt_git_core::{GitCli, LogScope, Repo};
use tt_git_testkit::{Sandbox, TestDriver};
use tt_git_tui::Config;
use tt_git_tui::panes::PaneId;

fn on() -> Config {
    Config::parse("[graph]\nbase_lane = true\n").unwrap()
}

/// main: one, two; topic: two more commits on top of it.
fn ahead() -> Sandbox {
    let sb = Sandbox::new();
    sb.commit_file("a.txt", "1\n", "one");
    sb.commit_file("a.txt", "2\n", "two");
    sb.checkout_new("topic");
    sb.commit_file("t.txt", "1\n", "topic one");
    sb.commit_file("t.txt", "2\n", "topic two");
    sb
}

/// Each commit as its lanes and subject.
fn drawn(t: &TestDriver) -> Vec<String> {
    let graph = t.app().graph();
    graph
        .rows()
        .iter()
        .zip(graph.commits())
        .map(|(row, c)| format!("{} {}", row.to_row().to_ascii(), c.summary))
        .collect()
}

const STRAIGHT: [&str; 4] = ["● topic two", "● topic one", "● two", "● one"];
const BESIDE: [&str; 4] = ["  ● topic two", "  ● topic one", "●─╯ two", "● one"];

#[test]
fn b_keeps_the_base_in_its_own_lane_and_saves_the_choice() {
    let sb = ahead();
    let config_file = sb.root().join("tt-config").join("config.toml");
    let mut t = TestDriver::with_size(Config::default(), &sb, 100, 30);
    t.app_mut().enable_themes(tt_git_tui::themes::ThemeOptions {
        dirs: Default::default(),
        config_path: Some(config_file.clone()),
    });
    assert_eq!(drawn(&t), STRAIGHT);

    t.press("B");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert_eq!(drawn(&t), BESIDE);
    assert!(
        t.app()
            .notice()
            .unwrap()
            .starts_with("base branch in its own lane, saved to")
    );
    assert_eq!(
        std::fs::read_to_string(&config_file).unwrap(),
        "[graph]\nbase_lane = true\n"
    );
    assert!(Config::load(&config_file).unwrap().graph.base_lane);

    t.press("B");
    assert_eq!(drawn(&t), STRAIGHT);
    assert_eq!(
        std::fs::read_to_string(&config_file).unwrap(),
        "[graph]\nbase_lane = false\n"
    );
}

#[test]
fn the_current_branch_alone_forks_where_it_left_the_base() {
    let sb = ahead();
    sb.checkout("main");
    sb.commit_file("a.txt", "3\n", "three");
    sb.checkout("topic");
    let mut t = TestDriver::with_size(on(), &sb, 100, 30);
    t.press("a");
    assert!(t.pane_title(PaneId::Graph).contains("Graph [current"));
    // main's newer commit isn't listed, so its lane starts at the fork.
    assert_eq!(drawn(&t), BESIDE);
}

#[test]
fn picking_another_base_moves_the_lane() {
    let sb = ahead();
    let mut t = TestDriver::with_size(on(), &sb, 100, 30);
    assert_eq!(drawn(&t), BESIDE);
    sb.git(&["config", "tt-git.baseBranch", "topic"]);
    t.send(tt_git_tui::action::Action::RepoChanged {
        refs: true,
        status: false,
    });
    assert_eq!(drawn(&t), STRAIGHT);
}

#[test]
fn a_filter_that_leaves_the_base_out_leaves_no_empty_lane() {
    let sb = ahead();
    let mut t = TestDriver::with_size(on(), &sb, 100, 30);
    t.press("/").type_text("topic").press("enter");
    assert_eq!(drawn(&t), ["● topic two", "● topic one"]);
}

#[test]
fn a_hidden_merge_at_the_base_gives_its_lane_to_the_commit_in_its_place() {
    let sb = Sandbox::new();
    sb.commit_file("a.txt", "1\n", "one");
    sb.checkout_new("side");
    sb.commit_file("s.txt", "1\n", "side one");
    sb.checkout("main");
    sb.merge("side");
    sb.checkout_new("topic");
    sb.commit_file("t.txt", "1\n", "topic one");
    let mut t = TestDriver::with_size(on(), &sb, 100, 30);
    t.press("m");
    assert_eq!(drawn(&t), ["  ● topic one", "●─╯ side one", "● one"]);
}

#[test]
fn loading_more_commits_keeps_the_lanes() {
    let sb = Sandbox::new();
    for i in 0..6 {
        sb.commit_file("a.txt", &format!("{i}\n"), &format!("main {i}"));
    }
    sb.git(&["branch", "old", "HEAD~3"]);
    sb.checkout_new("topic");
    sb.commit_file("t.txt", "1\n", "topic");
    sb.checkout("old");
    sb.commit_file("o.txt", "1\n", "old");

    let whole = drawn(&TestDriver::with_size(on(), &sb, 100, 30));
    assert_eq!(whole.len(), 8);
    for size in 1..8 {
        let mut config = on();
        config.graph.max_commits = size;
        let mut t = TestDriver::with_size(config, &sb, 100, 30);
        for _ in 0..10 {
            t.press("G");
        }
        assert_eq!(drawn(&t), whole, "{size} at a time");
    }
}

#[test]
fn the_base_tip_is_the_newest_of_its_local_and_remote_branch() {
    let sb = Sandbox::new();
    sb.commit_file("a.txt", "1\n", "one");
    sb.add_remote("origin");
    sb.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q", "origin"]);
    let pushed = sb.rev_parse("main");
    let git = GitCli::new(sb.path()).with_env(sb.env());
    let repo = Repo::discover(sb.path(), &git).unwrap();
    let tip = |setting: Option<&str>| repo.base_tip(setting, &LogScope::All).unwrap().map(|o| o.to_string());

    // Not pushed yet: main's own commits are on the base's line.
    let local = sb.commit_file("a.txt", "2\n", "two");
    assert_eq!(tip(None), Some(local.clone()));

    // Not pulled yet: so are origin's.
    sb.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q", "origin"]);
    sb.git(&["reset", "-q", "--hard", &pushed]);
    assert_eq!(tip(Some("main")), Some(local.clone()));

    // Diverged: the base itself.
    sb.commit_file("b.txt", "1\n", "other");
    assert_eq!(tip(Some("origin/main")), Some(local));
}

#[test]
fn unrelated_history_and_no_base_have_no_tip() {
    let sb = Sandbox::new();
    sb.commit_file("a.txt", "1\n", "one");
    sb.git(&["checkout", "-q", "--orphan", "pages"]);
    sb.commit_file("p.txt", "1\n", "page");
    let git = GitCli::new(sb.path()).with_env(sb.env());
    let repo = Repo::discover(sb.path(), &git).unwrap();
    let head = LogScope::Head { upstream: None };
    assert_eq!(repo.base_tip(None, &head).unwrap(), None, "shares no history");
    sb.git(&["branch", "-q", "-D", "main"]);
    assert_eq!(repo.base_tip(None, &LogScope::All).unwrap(), None, "no base branch");
}
