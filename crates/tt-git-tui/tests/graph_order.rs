use tt_git_core::LogOrder;
use tt_git_testkit::{Sandbox, TestDriver};
use tt_git_tui::Config;
use tt_git_tui::panes::PaneId;

/// main: one, then two after side's one commit, then a merge of side.
fn merged() -> Sandbox {
    let sb = Sandbox::new();
    sb.commit_file("a.txt", "1\n", "one");
    sb.checkout_new("side");
    sb.commit_file("s.txt", "1\n", "side one");
    sb.checkout("main");
    sb.commit_file("a.txt", "2\n", "two");
    sb.merge("side");
    sb
}

fn summaries(t: &TestDriver) -> Vec<String> {
    t.app()
        .graph()
        .commits()
        .iter()
        .filter(|c| !c.is_merge())
        .map(|c| c.summary.to_string())
        .collect()
}

#[test]
fn o_lists_the_graph_by_date_and_saves_the_choice() {
    let sb = merged();
    let config_file = sb.root().join("tt-config").join("config.toml");
    let mut t = TestDriver::with_size(Config::default(), &sb, 100, 30);
    t.app_mut().enable_themes(tt_git_tui::themes::ThemeOptions {
        dirs: Default::default(),
        config_path: Some(config_file.clone()),
    });
    // Topological order puts side's commit right under the merge.
    assert_eq!(summaries(&t), ["side one", "two", "one"]);

    t.press("O");
    assert!(t.app().error().is_none(), "{:?}", t.app().error());
    assert_eq!(summaries(&t), ["two", "side one", "one"]);
    assert!(t.pane_title(PaneId::Graph).contains("Graph [all · by date]"));
    assert!(t.app().notice().unwrap().starts_with("graph in date order, saved to"));
    assert_eq!(
        std::fs::read_to_string(&config_file).unwrap(),
        "[graph]\norder = \"date\"\n"
    );
    assert_eq!(Config::load(&config_file).unwrap().graph.order, LogOrder::Date);

    t.press("O");
    assert_eq!(summaries(&t), ["side one", "two", "one"]);
    assert!(t.pane_title(PaneId::Graph).contains("Graph [all] "));
    assert_eq!(
        std::fs::read_to_string(&config_file).unwrap(),
        "[graph]\norder = \"topo\"\n"
    );
}

#[test]
fn the_saved_order_applies_at_startup() {
    let sb = merged();
    let config = Config::parse("[graph]\norder = \"date\"\n").unwrap();
    let t = TestDriver::with_size(config, &sb, 100, 30);
    assert_eq!(summaries(&t), ["two", "side one", "one"]);
    assert!(t.pane_title(PaneId::Graph).contains("Graph [all · by date]"));
}
