//! Top-level application state, update and draw.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{self, UnboundedReceiver};
use tt_git_core::branches::matches_filter;
use tt_git_core::time::SharedClock;
use tt_git_core::{
    BranchDeletes, CheckoutPlan, CommitFile, FAST_FORWARD_UP_TO_DATE, FileState, GoneBranches, Head, IGNORE_TRACKED,
    LogFilter, LogOrder, NoStep, Repo, ResetMode, ResetPlan, Stash, StatusEntry, UNDO_CHANGES_KEPT, UndoStep,
    message_prefixes,
};

use crate::action::{Action, RefsSnapshot};
use crate::component::{Component, EventState};
use crate::config::{Alert, Config, UiStyle, ZoomStep};
use crate::editor::{self, EditTarget, EditorLaunch};
use crate::filter::FilterPanel;
use crate::geom::Rect;
use crate::jobs::{Ctx, JobTracker, LatestJob, Reload};
use crate::keymap::{Command, Context, KeyCode, KeyCombo, KeyModifiers, Keymap, KeymapError};
use crate::layout::View;
use crate::loaders;
use crate::modal::{GitOp, Modal, ModalOutcome, PaletteItem, PaletteTarget, PromptAction};
use crate::mouse::{FilterSpot, MouseInput, MouseKind, MouseTarget, PaletteSpot};
use crate::new_commits::{self, NewCommits, Pending, Tips, Watch};
use crate::panes::{
    BlameView, BranchFocus, BranchTab, BranchesPane, DetailsPane, DetailsSubject, GraphPane, LoadToken, PaneId,
    SavedDetails, StatusPane, TextPos, TextSelection,
};
use crate::theme::Theme;
use crate::view::dialogs::HelpTab;
use crate::watcher::RepoWatcher;

mod agent;
mod alerts;
mod background_fetch;
mod editor_pane;
mod fonts;
mod pane_commands;
mod panes;
mod plugins;
mod taskbar;
mod themes;
pub use alerts::AlertSettings;
pub use fonts::FontChoice;
pub use pane_commands::PaneCommand;
pub use panes::PaneRequest;
pub use plugins::PluginOptions;
pub use taskbar::{JobProgress, RepoAlert};

/// The longest gap between the clicks of a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Worktree folders walked at once for their sizes. Walking all 22 of a big
/// repo's worktrees together made git commands 2-5x slower until they were
/// done (the graph lagged as you moved through the list); 4 left git
/// unaffected and still finishes in seconds.
const SIZE_JOBS: usize = 4;

/// Commands always listed in the help bar after the focused pane's own.
const GLOBAL_HELP: &[Command] = &[Command::FocusNext, Command::Help, Command::Quit];

/// Global commands listed in the help popup.
const ALL_GLOBAL: &[Command] = &[
    Command::FocusGraph,
    Command::FocusStatus,
    Command::FocusBranches,
    Command::FocusDetails,
    Command::FocusNext,
    Command::FocusPrev,
    Command::FocusLeft,
    Command::FocusDown,
    Command::FocusUp,
    Command::FocusRight,
    Command::Zoom,
    Command::MoveUp,
    Command::MoveDown,
    Command::PageUp,
    Command::PageDown,
    Command::Top,
    Command::Bottom,
    Command::Refresh,
    Command::Pull,
    Command::Push,
    Command::Undo,
    Command::Help,
    Command::Quit,
];

/// Global commands listed in the help popup and the palette of a front end
/// that zooms (see [`App::enable_ui_zoom`]).
pub const ZOOM_COMMANDS: &[Command] = &[Command::ZoomIn, Command::ZoomOut, Command::ResetZoom];

/// Global commands listed in the help popup and the palette of a front end
/// that notifies (see [`App::enable_notifications`]).
pub const ALERT_COMMANDS: &[Command] = &[Command::Notifications, Command::TestNotification];

/// How often the front end sends [`Action::Tick`].
pub const TICK: Duration = Duration::from_millis(250);

/// Ticks of [`TICK`] in a second.
const TICKS_PER_SEC: u64 = 1000 / TICK.as_millis() as u64;

/// The spinner beside a running git operation, one frame per tick.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// How long a notice shows next to a running operation before only the
/// operation is left.
const NOTICE_HOLD: u64 = 3 * TICKS_PER_SEC;

/// How long a `✓` notice stays green before it fades to muted.
const SUCCESS_FADE: u64 = 5 * TICKS_PER_SEC;

/// Branches checked for conflicts per git command. Each merge takes some
/// milliseconds, so in a repo with hundreds of branches the marks fill in a
/// batch at a time instead of all at once after a long wait.
const MERGE_CHECK_BATCH: usize = 50;

/// The `/` prompt's presets are the most used of the subject prefixes in
/// this many of the newest commits, so they follow the repo's current habits.
const PRESET_COMMITS: usize = 1000;
const PRESET_COUNT: usize = 8;

/// A key hint in the help bar: the key, displayed, and what it does.
pub type KeyHint<'a> = (&'a str, &'static str);

/// How a piece of the help bar's status slot looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusLook {
    Muted,
    /// A fresh `✓` notice.
    Success,
    /// A git operation running.
    Busy,
}

/// A git write in flight, shown in the help bar until it's done.
#[derive(Debug)]
struct Busy {
    /// The op's [`GitOp::label`], to find it again when it's done.
    label: String,
    /// What the help bar says while it runs: `pushing main → origin/main`.
    doing: String,
    /// What it says once it's done: `pushed main → origin/main`.
    done: String,
    /// [`App::ticks`] when it started.
    since: u64,
    /// It talks to a remote, so the taskbar shows it ([`App::take_job_progress`]).
    network: bool,
    /// See [`moves_head`].
    moves_head: bool,
}

/// Whether `op` can move the branch checked out here, so its new commits
/// are this window's own rather than news.
fn moves_head(op: &GitOp) -> bool {
    !taskbar::is_network(op) || matches!(op, GitOp::Pull | GitOp::FastForward { .. })
}

/// How long a local branch that just notified holds its next new commits:
/// a minute.
const LOCAL_COMMITS_HOLD: u64 = 60 * TICKS_PER_SEC;

/// A git load for the details pane's subject.
#[derive(Debug, Clone, PartialEq)]
enum DetailsLoad {
    Commit(String),
    CommitFiles(String),
    File(StatusEntry),
    Stage(StatusEntry),
    Stash(Stash),
    /// A folder in the status tree, with its changed files.
    Folder {
        folder: String,
        entries: Vec<StatusEntry>,
    },
}

impl DetailsLoad {
    fn subject(&self) -> DetailsSubject {
        match self {
            DetailsLoad::Commit(oid) => DetailsSubject::Commit(oid.clone()),
            DetailsLoad::CommitFiles(oid) => DetailsSubject::CommitFiles(oid.clone()),
            DetailsLoad::File(entry) => DetailsSubject::File(entry.path.clone()),
            DetailsLoad::Stage(entry) => DetailsSubject::Stage(entry.path.clone()),
            DetailsLoad::Stash(stash) => DetailsSubject::Stash(stash.oid.clone()),
            DetailsLoad::Folder { folder, .. } => DetailsSubject::Folder(folder.clone()),
        }
    }

    /// Index into [`App::details_jobs`]: one at a time of each kind.
    fn kind(&self) -> usize {
        match self {
            DetailsLoad::Commit(_) => 0,
            DetailsLoad::CommitFiles(_) => 1,
            DetailsLoad::File(_) => 2,
            DetailsLoad::Stage(_) => 3,
            DetailsLoad::Stash(_) => 4,
            DetailsLoad::Folder { .. } => 5,
        }
    }
}

/// A focused branch's history load, waiting for or holding its slot.
#[derive(Debug, Clone)]
struct HistoryLoad {
    load: LoadToken,
    focus: BranchFocus,
    limit: usize,
}

impl PartialEq for HistoryLoad {
    fn eq(&self, other: &Self) -> bool {
        self.load.generation() == other.load.generation()
    }
}

/// Where `esc` goes back to from a view opened on top of another (blame,
/// or the commit opened from a blamed line): the details shown before, and
/// the focus and layout they were shown with.
#[derive(Debug)]
struct Back {
    details: SavedDetails,
    /// How the view on top names it, after its title.
    label: String,
    focus: PaneId,
    zoom: Zoom,
    details_open: bool,
}

/// How much of the screen the graph and details panes take. `+`, or the
/// focused pane's number again, toggles between [`Zoom::Off`] and [`Zoom::Full`] (or [`Zoom::Status`] from the
/// status pane); `space` in a fullscreen graph opens details below it in
/// [`Zoom::Wide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Zoom {
    #[default]
    Off,
    /// Only graph and details (if it's open), at full width.
    Wide,
    /// Status in a narrow full-height column, with graph and details (if
    /// it's open) beside it.
    Status,
    /// One pane fills the screen.
    Full(PaneId),
}

pub struct App {
    ctx: Ctx,
    config: Config,
    keymap: Keymap,
    theme: Theme,
    /// Where themes are found and config.toml is, once
    /// [`enable_themes`](Self::enable_themes) has run.
    themes: Option<crate::themes::ThemeOptions>,
    /// The name of the theme on screen.
    theme_name: String,
    /// The file the theme came from and how it looked when read, checked
    /// every second so a change (`omarchy theme set`, an edit) shows at once.
    theme_file: Option<(std::path::PathBuf, crate::themes::Stamp)>,
    /// The theme to go back to if the theme picker is cancelled.
    theme_before_picker: Option<crate::themes::LoadedTheme>,
    repo: Repo,
    focus: PaneId,
    zoom: Zoom,
    /// Details is open in place of the layout's `details = true` node.
    details_open: bool,
    /// The zoom to go back to when the staging view closes.
    zoom_before_staging: Zoom,
    status: StatusPane,
    branches: BranchesPane,
    graph: GraphPane,
    details: DetailsPane,
    /// HEAD as of the last refs load.
    head: Option<Head>,
    clock: SharedClock,
    graph_limit: usize,
    modal: Option<Modal>,
    /// Write operations in flight, oldest first.
    busy: Vec<Busy>,
    /// What the taskbar shows of `busy`.
    jobs: taskbar::JobState,
    /// Ticks since the app started, for the spinner and how long things
    /// have been showing.
    ticks: u64,
    /// The notice last drawn and the tick it was first drawn at.
    notice_drawn: (Option<String>, u64),
    /// Select HEAD in the graph once refs reload (after commit/checkout).
    select_head: bool,
    /// An undo is being worked out or run; another press waits.
    undo_pending: bool,
    /// A check for a tt-git update is running.
    update_checking: bool,
    /// Fetching on a timer (`[fetch] interval`).
    background_fetch: background_fetch::BackgroundFetch,
    /// Worktree changes are being counted, and whether to count again
    /// when that's done (something changed meanwhile).
    worktree_count: (bool, bool),
    /// Worktree sizes being measured right now.
    worktree_sizing: usize,
    /// Branches are being checked for conflicts with the base.
    merge_checking: bool,
    /// Worktrees waiting for a measuring job, last first, each with the
    /// worktrees nested in it to leave out.
    worktree_size_queue: Vec<(std::path::PathBuf, Vec<std::path::PathBuf>)>,
    /// The worktrees whose sizes were last measured. Walking a folder can
    /// be slow, so a refresh measures again only when this list changes.
    worktree_sized: Vec<std::path::PathBuf>,
    /// The worktree to open in place of this repository once the app quits.
    reopen: Option<Repo>,
    /// The front end can open another repository (the desktop app).
    opens_repos: bool,
    /// [`Command::OpenRepository`] ran, for the front end to take.
    open_repo_wanted: bool,
    /// A file to preview with Quick Look, for the front end to take.
    quick_look: Option<std::path::PathBuf>,
    /// The front end can zoom (the desktop app).
    zooms: bool,
    /// A zoom command ran, for the front end to take.
    zoom_wanted: Option<ZoomStep>,
    /// The front end can draw in any font (the desktop app).
    chooses_fonts: bool,
    /// [`Command::Font`] ran, for the front end to take.
    font_picker_wanted: bool,
    /// The font picked in the picker, for the front end to take.
    font_picked: Option<Option<String>>,
    /// The front end has styles to switch between (the desktop app).
    styles: bool,
    /// The front end notifies (the desktop app).
    notifies: bool,
    /// A notifications setting changed in this window, for the front end
    /// to take.
    alerts_changed: bool,
    /// [`Command::TestNotification`] ran, for the front end to take.
    test_notification_wanted: bool,
    /// [`Command::WindowStyle`] ran, for the front end to take.
    style_wanted: bool,
    /// The front end updates itself (the desktop app, from its own
    /// download), so [`Command::SelfUpdate`] is handed to it rather than
    /// running `tt-git update`.
    delegates_update: bool,
    /// [`Command::SelfUpdate`] ran, for a front end that
    /// [delegates](Self::delegate_self_update) it to take.
    self_update_wanted: bool,
    watcher: Option<RepoWatcher>,
    plugins: Option<plugins::PluginState>,
    panes: Vec<crate::pty_pane::PtyPane>,
    next_pane_id: u64,
    release_keys: Vec<KeyCombo>,
    pane_zoom_keys: Vec<KeyCombo>,
    /// The zoom to go back to while a split plugin pane is fullscreen by
    /// its zoom key; any other zoom change drops it.
    zoom_before_pane: Option<Zoom>,
    /// (main, details) areas from the last frame, for sizing new panes.
    layout_rects: (Rect, Rect),
    /// The front end's cell (width, height) in `layout_rects`' units.
    cell_size: (u16, u16),
    show_help: bool,
    /// What's typed into the help popup to narrow its list.
    help_query: String,
    /// The help popup's tab: its keys or About.
    help_tab: HelpTab,
    error: Option<String>,
    /// Text picked out of the error popup with the mouse; see
    /// [`error_selection`](Self::error_selection).
    error_select: Option<TextSelection>,
    notice: Option<String>,
    /// The notice a plugin's failure put up, which opens the plugin logs
    /// when clicked while it's showing.
    plugin_notice: Option<String>,
    /// Text waiting for the runner to put on the clipboard.
    clipboard: Option<String>,
    /// An editor waiting for the runner to start.
    editor: Option<EditorLaunch>,
    /// The ref tips of the last refs load, to spot new commits by.
    tips: Option<Tips>,
    /// New commits waiting for the front end to take.
    new_commits: Pending,
    /// This window is moving the branch checked out here (a commit, rebase,
    /// reset): refs loads up to and including the first with at least this
    /// generation don't count its new commits as news.
    own_head_move: Option<u64>,
    should_quit: bool,
    pane_areas: Vec<(PaneId, Rect)>,
    /// The last left click on a pane's body: when, and which pane and row,
    /// to spot a double click.
    last_click: Option<(Instant, PaneId, usize)>,
    /// Something on screen may have changed since the last frame.
    dirty: bool,
    /// The last frame showed the terminal cursor (in a focused plugin pane).
    /// Every frame re-sends show-cursor and its position, so such frames keep
    /// coming on ticks, as they always have.
    cursor_shown: bool,
    /// The load the details subject still needs (and whether it must rerun
    /// even if that load is running), started once details is on screen.
    details_wanted: Option<(DetailsLoad, bool)>,
    /// Details loads by [`DetailsLoad::kind`].
    details_jobs: [LatestJob<DetailsLoad>; 6],
    /// Diffs for the details files view.
    file_diff_job: LatestJob<(String, CommitFile)>,
    /// Branch histories for the graph's focused branch.
    history_job: LatestJob<HistoryLoad>,
    /// Views to go back to with `esc`, the latest last. Only while details
    /// has the focus.
    back: Vec<Back>,
    refs_reload: Reload,
    status_reload: Reload,
    /// The `/` presets worked out from the unfiltered graph, for while it's
    /// filtered. Unused when config.toml sets them.
    message_presets: Option<Vec<String>>,
}

impl App {
    /// Creates the app and the receiving end of its action channel. Call
    /// [`start`](Self::start) inside a tokio runtime to begin loading.
    pub fn new(
        config: Config,
        repo: Repo,
        clock: SharedClock,
    ) -> Result<(Self, UnboundedReceiver<Action>), KeymapError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let keymap = config.keymap()?;
        let parse_keys = |keys: &[String]| keys.iter().filter_map(|k| k.parse().ok()).collect();
        let release_keys = parse_keys(&config.plugins.pane_release_keys);
        let pane_zoom_keys = parse_keys(&config.plugins.pane_zoom_keys);
        let mut graph = GraphPane::new(clock.clone());
        graph.max_lanes = config.graph.max_lanes;
        graph.dates = config.graph.dates;
        graph.lanes = config.graph.lanes;
        graph.order = config.graph.order;
        graph.base_lane = config.graph.base_lane;
        let mut status = StatusPane::new(repo.name());
        status.set_tree(config.status.tree);
        if config.graph.filter_to_cwd
            && let Some(folder) = repo.start_prefix()
        {
            graph.filter.path = Some(folder.to_string());
            status.set_folder(Some(folder.to_string()));
        }
        for key in &config.unknown_keys {
            tracing::warn!("config: ignoring unknown key {key}");
        }
        let notice = crate::config::unknown_keys_notice(&config.unknown_keys);
        let app = Self {
            ctx: Ctx::new(tx),
            graph_limit: config.graph.max_commits.max(1),
            config,
            keymap,
            theme: Theme::default(),
            themes: None,
            theme_name: crate::themes::DEFAULT.into(),
            theme_file: None,
            theme_before_picker: None,
            status,
            repo,
            focus: PaneId::Graph,
            zoom: Zoom::Off,
            details_open: false,
            zoom_before_staging: Zoom::Off,
            branches: BranchesPane::new(clock.clone()),
            graph,
            details: DetailsPane::default(),
            head: None,
            clock,
            modal: None,
            busy: Vec::new(),
            jobs: taskbar::JobState::default(),
            ticks: 0,
            notice_drawn: (None, 0),
            select_head: false,
            undo_pending: false,
            update_checking: false,
            background_fetch: background_fetch::BackgroundFetch::default(),
            worktree_count: (false, false),
            worktree_sizing: 0,
            merge_checking: false,
            worktree_size_queue: Vec::new(),
            worktree_sized: Vec::new(),
            reopen: None,
            opens_repos: false,
            zooms: false,
            zoom_wanted: None,
            chooses_fonts: false,
            font_picker_wanted: false,
            font_picked: None,
            styles: false,
            notifies: false,
            alerts_changed: false,
            test_notification_wanted: false,
            style_wanted: false,
            open_repo_wanted: false,
            quick_look: None,
            delegates_update: false,
            self_update_wanted: false,
            watcher: None,
            plugins: None,
            panes: Vec::new(),
            next_pane_id: 1,
            release_keys,
            pane_zoom_keys,
            zoom_before_pane: None,
            // A guess in terminal cells until the first frame reports the
            // real areas; `cell_size` stays 1×1 until a front end sets it.
            layout_rects: (Rect::new(0, 0, 120, 40), Rect::new(0, 0, 80, 15)),
            cell_size: (1, 1),
            show_help: false,
            help_query: String::new(),
            help_tab: HelpTab::Keys,
            error: None,
            error_select: None,
            notice,
            plugin_notice: None,
            clipboard: None,
            tips: None,
            new_commits: Pending::default(),
            own_head_move: None,
            editor: None,
            should_quit: false,
            pane_areas: Vec::new(),
            last_click: None,
            dirty: true,
            cursor_shown: false,
            details_wanted: None,
            details_jobs: Default::default(),
            file_diff_job: LatestJob::default(),
            history_job: LatestJob::default(),
            back: Vec::new(),
            refs_reload: Reload::default(),
            status_reload: Reload::default(),
            message_presets: None,
        };
        Ok((app, rx))
    }

    /// Runs background jobs on `runtime`, so the app can be driven from a
    /// thread outside it. Call before [`start`](Self::start).
    pub fn set_runtime(&self, runtime: tokio::runtime::Handle) {
        self.ctx.set_runtime(runtime);
    }

    /// Kicks off the initial loads and the file watcher.
    pub fn start(&mut self) {
        self.update(Action::Refresh);
        if self.config.watch && self.watcher.is_none() {
            match crate::watcher::watch(self.repo.clone(), self.ctx.clone()) {
                Ok(w) => self.watcher = Some(w),
                Err(e) => tracing::warn!("file watching disabled: {e}"),
            }
        }
        self.start_plugins();
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// The worktree asked for with [`Action::OpenWorktree`]: once the app
    /// has quit, the caller opens it in a new app.
    pub fn reopen(&self) -> Option<&Repo> {
        self.reopen.as_ref()
    }

    /// Takes [`reopen`](Self::reopen).
    pub fn take_reopen(&mut self) -> Option<Repo> {
        self.reopen.take()
    }

    /// Says the front end can open another repository, which offers
    /// [`Command::OpenRepository`] in the palette.
    pub fn enable_open_repository(&mut self) {
        self.opens_repos = true;
    }

    pub fn opens_repos(&self) -> bool {
        self.opens_repos
    }

    /// Says the front end updates itself (the desktop app, whose packages
    /// `tt-git update`'s install scripts don't know): [`Command::SelfUpdate`]
    /// then asks it to, through [`take_self_update`](Self::take_self_update).
    pub fn delegate_self_update(&mut self) {
        self.delegates_update = true;
    }

    /// Whether [`Command::SelfUpdate`] ran since the last call, in a front
    /// end that [delegates](Self::delegate_self_update) it.
    pub fn take_self_update(&mut self) -> bool {
        std::mem::take(&mut self.self_update_wanted)
    }

    /// Says the front end can zoom, which offers [`ZOOM_COMMANDS`] in the
    /// palette and the help popup.
    pub fn enable_ui_zoom(&mut self) {
        self.zooms = true;
    }

    pub fn zooms(&self) -> bool {
        self.zooms
    }

    /// The zoom command that ran since the last call, if one did: the front
    /// end works out the new zoom and reports it with
    /// [`ui_zoomed`](Self::ui_zoomed).
    pub fn take_ui_zoom(&mut self) -> Option<ZoomStep> {
        self.zoom_wanted.take()
    }

    /// The front end zoomed to `percent`: says so, and saves it as
    /// `ui.zoom` in config.toml when it changed.
    pub fn ui_zoomed(&mut self, percent: u16) {
        if percent == self.config.ui.zoom {
            self.notice = Some(format!("zoom {percent}%"));
            return;
        }
        self.config.ui.zoom = percent;
        match self.save_setting("ui", "zoom", &percent.to_string()) {
            Some(Err(e)) => self.error = Some(format!("couldn't save the zoom to {e}")),
            _ => self.notice = Some(format!("zoom {percent}%")),
        }
    }

    /// Says the front end can switch between a native and a terminal
    /// style, which offers [`Command::WindowStyle`] in the palette.
    pub fn enable_ui_style(&mut self) {
        self.styles = true;
    }

    pub fn styles(&self) -> bool {
        self.styles
    }

    /// Whether [`Command::WindowStyle`] ran since the last call: the front
    /// end switches style and reports it with [`ui_styled`](Self::ui_styled).
    pub fn take_ui_style(&mut self) -> bool {
        std::mem::take(&mut self.style_wanted)
    }

    /// The front end switched to `style`: says so, and saves it as
    /// `ui.style` in config.toml.
    pub fn ui_styled(&mut self, style: UiStyle) {
        self.config.ui.style = style;
        let name = format!("{} style", style.name());
        let value = toml::Value::String(style.name().to_string()).to_string();
        match self.save_setting("ui", "style", &value) {
            Some(Err(e)) => self.error = Some(format!("couldn't save the style to {e}")),
            _ => self.notice = Some(name),
        }
        self.dirty = true;
    }

    /// Whether [`Command::OpenRepository`] ran since the last call: the
    /// front end then asks which repository to open.
    pub fn take_open_repository(&mut self) -> bool {
        std::mem::take(&mut self.open_repo_wanted)
    }

    /// Says the front end can preview files with Quick Look (on macOS),
    /// which offers [`Command::QuickLook`] and [`Command::QuickLookOld`] in
    /// the details pane. It takes the files with
    /// [`take_quick_look`](Self::take_quick_look) and removes the copies
    /// with [`quick_look::clean_up`](crate::quick_look::clean_up) when it
    /// quits.
    pub fn enable_quick_look(&mut self) {
        self.details.quick_look = true;
    }

    /// The file a Quick Look command asked to preview since the last call:
    /// a copy under [`quick_look::dir`](crate::quick_look::dir), or a file
    /// in the working tree.
    pub fn take_quick_look(&mut self) -> Option<std::path::PathBuf> {
        self.quick_look.take()
    }

    pub fn focus(&self) -> PaneId {
        self.focus
    }

    pub fn zoom(&self) -> Zoom {
        self.zoom
    }

    /// Every zoom change goes through here: fullscreen details has room
    /// for the file list beside the diff.
    fn set_zoom(&mut self, zoom: Zoom) {
        self.zoom = zoom;
        self.zoom_before_pane = None;
        self.details.set_files_beside(zoom == Zoom::Full(PaneId::Details));
    }

    /// Whether `pane` is on screen with the current layout, zoom and details state.
    pub fn shows(&self, pane: PaneId) -> bool {
        match self.zoom {
            Zoom::Full(full) => pane == full,
            _ => self.config.layout.shows(pane, self.view()),
        }
    }

    /// What the graph's border says about the repo while zoom has it on
    /// screen without the status pane: the branch, its upstream and the
    /// changed files ([`StatusPane::zoomed_summary`]). `None` when status
    /// is showing or the graph isn't.
    pub fn zoomed_summary(&self) -> Option<String> {
        let zoomed = self.zoom != Zoom::Off;
        (zoomed && self.shows(PaneId::Graph) && !self.shows(PaneId::Status)).then(|| self.status.zoomed_summary())
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    pub fn graph(&self) -> &GraphPane {
        &self.graph
    }

    pub fn details(&self) -> &DetailsPane {
        &self.details
    }

    pub fn status(&self) -> &StatusPane {
        &self.status
    }

    pub fn branches(&self) -> &BranchesPane {
        &self.branches
    }

    /// Whether the key presses now type text: a prompt, the palette, the
    /// filter panel, the help popup's search, or a pane's own (a branch
    /// filter, a search). A front end with an input method (IME) takes
    /// composed text only then, so that elsewhere keys stay commands.
    pub fn takes_text(&self) -> bool {
        if self.error.is_some() {
            return false;
        }
        if let Some(modal) = &self.modal {
            return matches!(modal, Modal::Palette { .. } | Modal::Prompt { .. } | Modal::Filter(_));
        }
        if self.show_help {
            return self.help_tab != HelpTab::About;
        }
        self.focused().wants_text_input()
    }

    /// The key binding context in effect: the focused pane's.
    pub fn keymap_context(&self) -> Context {
        self.focused().context()
    }

    /// The focused pane's commands, in the order its help popup lists them.
    pub fn focused_commands(&self) -> &[Command] {
        self.focused().commands()
    }

    /// What the focused pane calls `cmd`, which can depend on what it shows.
    pub fn focused_label(&self, cmd: Command) -> &'static str {
        self.focused().label(cmd)
    }

    pub fn modal(&self) -> Option<&Modal> {
        self.modal.as_ref()
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn jobs(&self) -> &JobTracker {
        self.ctx.jobs()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The selection in the error popup, while it's in the message shown and
    /// picks something out (or is being dragged).
    pub fn error_selection(&self) -> Option<&TextSelection> {
        let message = self.error.as_deref()?;
        self.error_select
            .as_ref()
            .filter(|s| s.is_of(message) && (s.dragging || !s.is_empty()))
    }

    /// Whether a selection is being dragged out, in the details pane's text
    /// or the error popup.
    pub fn selecting(&self) -> bool {
        self.details.selecting() || self.error_selection().is_some_and(|s| s.dragging)
    }

    /// Whether [`Action::CopySelection`] has something to copy: the error
    /// popup always does, and otherwise text selected in the details pane.
    pub fn can_copy_selection(&self) -> bool {
        self.error.is_some() || self.details.selection().is_some_and(|s| !s.is_empty())
    }

    fn select_error(&mut self, at: TextPos, extend: bool) {
        let Some(message) = self.error.as_deref() else {
            return;
        };
        match &mut self.error_select {
            Some(sel) if extend && sel.dragging && sel.is_of(message) => sel.extend(at),
            // A drag that didn't start in the message.
            _ if extend => {}
            slot => {
                *slot = Some(TextSelection::new(
                    Arc::new(message.lines().map(str::to_string).collect()),
                    at,
                ))
            }
        }
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Whether clicking the notice does something: it's a plugin's failure,
    /// and opens the plugin logs.
    pub fn notice_clickable(&self) -> bool {
        self.notice.is_some() && self.notice == self.plugin_notice
    }

    /// Whether a new frame could differ from the last one, clearing the flag.
    /// Input and actions that may change what's shown set it; the runner
    /// skips drawing while it's clear.
    pub fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Takes the text a command copied, for the runner to send to the terminal.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    /// Takes the commits that arrived since the last call, when
    /// `[ui] notifications` is on: on remote-tracking branches, and on
    /// local branches from outside this window, as `[ui.alerts]` picks.
    /// The first refs load brings none: only later changes do.
    pub fn take_new_commits(&mut self) -> Option<NewCommits> {
        self.new_commits.take()
    }

    /// Takes the editor a command asked for, for the runner to start. It
    /// reports back with [`Action::EditorFinished`].
    pub fn take_editor(&mut self) -> Option<EditorLaunch> {
        self.editor.take()
    }

    /// The terminal's title: `<repo> - tt-git`, like lazygit's.
    pub fn terminal_title(&self) -> String {
        format!("{} - tt-git", self.repo.name())
    }

    /// The desktop window's title: the repository's folder name. The app
    /// icon beside it already says it's tt-git.
    pub fn window_title(&self) -> String {
        self.repo.name().to_string()
    }

    /// Where each pane was drawn in the last frame.
    pub fn pane_area(&self, pane: PaneId) -> Option<Rect> {
        self.pane_areas.iter().find(|(p, _)| *p == pane).map(|(_, r)| *r)
    }

    /// Where every pane was drawn in the last frame.
    pub fn pane_areas(&self) -> &[(PaneId, Rect)] {
        &self.pane_areas
    }

    /// The area under the help bar that panes and popups were drawn in
    /// last frame.
    pub fn main_area(&self) -> Rect {
        self.layout_rects.0
    }

    /// Starts a frame: call before drawing one. Times the notice from when
    /// it's first shown.
    pub fn begin_frame(&mut self) {
        self.cursor_shown = false;
        if self.notice != self.notice_drawn.0 {
            self.notice_drawn = (self.notice.clone(), self.ticks);
        }
    }

    /// Where the front end drew each pane this frame, the area under the
    /// help bar they share, and where details goes (or would go once
    /// opened, for sizing split plugin panes).
    pub fn set_layout(&mut self, panes: Vec<(PaneId, Rect)>, main: Rect, details: Rect) {
        self.pane_areas = panes;
        self.layout_rects = (main, details);
    }

    /// The frame showed the terminal cursor (in a focused plugin pane), so
    /// frames keep coming on ticks to place it.
    pub fn set_cursor_shown(&mut self) {
        self.cursor_shown = true;
    }

    /// The settings in effect.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// What the layout shows: details opened, graph and details wide.
    pub fn view(&self) -> View {
        View {
            details: self.details_open,
            wide: self.zoom == Zoom::Wide,
            status_column: self.zoom == Zoom::Status,
        }
    }

    pub fn status_mut(&mut self) -> &mut StatusPane {
        &mut self.status
    }

    pub fn branches_mut(&mut self) -> &mut BranchesPane {
        &mut self.branches
    }

    pub fn graph_mut(&mut self) -> &mut GraphPane {
        &mut self.graph
    }

    pub fn details_mut(&mut self) -> &mut DetailsPane {
        &mut self.details
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Whether the help popup is open.
    pub fn shows_help(&self) -> bool {
        self.show_help
    }

    /// What's typed into the help popup to narrow its list.
    pub fn help_query(&self) -> &str {
        &self.help_query
    }

    /// The help popup's tab.
    pub fn help_tab(&self) -> HelpTab {
        self.help_tab
    }

    /// What the help bar's slot on the right says, in pieces with how each
    /// looks: the notice, then what git operations are running. Empty when
    /// there's neither. While something runs, a notice shows beside it for
    /// a moment, then only the operation is left.
    pub fn help_status(&self) -> Vec<(String, StatusLook)> {
        let mut parts = Vec::new();
        if let Some(notice) = &self.notice
            && (self.busy.is_empty() || self.notice_age() < NOTICE_HOLD)
        {
            let look = if notice.starts_with('✓') && self.notice_age() < SUCCESS_FADE {
                StatusLook::Success
            } else {
                StatusLook::Muted
            };
            parts.push((notice.clone(), look));
        }
        if let Some(line) = self.busy_line() {
            if !parts.is_empty() {
                parts.push((" · ".into(), StatusLook::Muted));
            }
            parts.push((line, StatusLook::Busy));
        }
        if !parts.is_empty() {
            parts.insert(0, (" │ ".into(), StatusLook::Muted));
        }
        parts
    }

    /// The help bar's key hints as (key, label): the focused pane's
    /// commands, which show where they fit, and the global ones that always
    /// show. A global whose key the pane uses for something else isn't
    /// listed.
    pub fn help_hints(&self) -> (Vec<KeyHint<'_>>, Vec<KeyHint<'_>>) {
        let context = self.focused().context();
        let hint = |cmd: &Command| {
            self.keymap
                .display_key_text(context, *cmd)
                .map(|key| (key, self.focused().label(*cmd)))
        };
        let globals = GLOBAL_HELP
            .iter()
            .filter(|cmd| {
                self.keymap
                    .display_key(context, **cmd)
                    .is_some_and(|key| self.keymap.lookup(context, key) == Some(**cmd))
            })
            .filter_map(hint)
            .collect();
        let pane = self.focused().commands().iter().filter_map(hint).collect();
        (pane, globals)
    }

    /// A key press from the front end: [`handle_key`](Self::handle_key),
    /// and the next frame may differ.
    pub fn key_pressed(&mut self, key: KeyCombo) {
        self.dirty = true;
        self.handle_key(key);
    }

    /// The front end's screen changed size.
    pub fn resized(&mut self) {
        self.dirty = true;
    }

    /// Whether the app wants terminal mouse capture.
    pub fn wants_mouse(&self) -> bool {
        self.config.mouse
    }

    /// A mouse event, with what it was over. The front end only sends them
    /// while [`wants_mouse`](Self::wants_mouse).
    pub fn handle_mouse(&mut self, m: MouseInput) {
        // Only these do anything; any-motion capture also reports every move.
        if m.kind != MouseKind::Other {
            self.dirty = true;
        }
        self.mouse(m);
        self.flush_details();
    }

    fn mouse(&mut self, m: MouseInput) {
        if self.error.is_none()
            && let Some(modal @ Modal::Palette { .. }) = &mut self.modal
        {
            // A click on an entry runs it as enter would; outside closes it;
            // the wheel moves the highlight.
            let spot = match m.target {
                MouseTarget::Palette(spot) => spot,
                _ => PaletteSpot::Nothing,
            };
            let key = match (m.kind, spot) {
                (MouseKind::Click, PaletteSpot::Row(n)) if modal.palette_pick_row(n) => Some(KeyCode::Enter),
                (MouseKind::Click | MouseKind::RightClick, PaletteSpot::Outside) => Some(KeyCode::Esc),
                (MouseKind::ScrollUp, _) => Some(KeyCode::Up),
                (MouseKind::ScrollDown, _) => Some(KeyCode::Down),
                _ => None,
            };
            if let Some(code) = key {
                self.key(KeyCombo::plain(code));
            }
            return;
        }
        if self.error.is_none()
            && let Some(Modal::Filter(panel)) = &mut self.modal
        {
            let spot = match m.target {
                MouseTarget::Filter(spot) => spot,
                _ => FilterSpot::Nothing,
            };
            let outcome = panel.handle_mouse(m.kind, spot);
            self.modal_outcome(outcome);
            return;
        }
        // Popups and floating plugin panes own the screen.
        if self.modal.is_some() || self.error.is_some() || self.show_help || self.panes.iter().any(|p| p.is_modal()) {
            return;
        }
        let MouseTarget::Pane { pane, body_row, part } = m.target else {
            return;
        };
        if pane == PaneId::Details && self.has_split_pane() {
            if matches!(m.kind, MouseKind::Click | MouseKind::RightClick) {
                self.focus = PaneId::Details;
            }
            return;
        }
        let ctx = self.ctx.clone();
        match m.kind {
            MouseKind::Click | MouseKind::RightClick => {
                let right = m.kind == MouseKind::RightClick;
                if pane == PaneId::Details && m.ctrl && !right {
                    if let Some(row) = body_row {
                        self.ctrl_click_details(row);
                    }
                    return;
                }
                let before = self.focus;
                self.focus = pane;
                let target = self.pane_mut(pane);
                let handled = part.is_some_and(|part| target.on_click_part(part, &ctx));
                let row = body_row.filter(|_| !handled);
                if let Some(row) = row {
                    target.on_click(row, &ctx);
                }
                if self.focus != before {
                    self.refresh_details(false);
                }
                let double = match row {
                    Some(row) if !right => self.is_double_click(pane, row),
                    _ => {
                        self.last_click = None;
                        false
                    }
                };
                if double && let Some(cmd) = row.and_then(|r| self.pane_mut(pane).double_click(r)) {
                    self.update(Action::Command(cmd));
                }
            }
            MouseKind::ScrollDown | MouseKind::ScrollUp => {
                let down = m.kind == MouseKind::ScrollDown;
                let cmd = if down { Command::MoveDown } else { Command::MoveUp };
                for _ in 0..3 {
                    let target = self.pane_mut(pane);
                    if !part.is_some_and(|part| target.on_scroll_part(part, down, &ctx)) {
                        target.on_command(cmd, &ctx);
                    }
                }
            }
            MouseKind::Other => {}
        }
    }

    /// Notes a click on `pane`'s body `row`, returning whether it's the
    /// second of a double click: the same row clicked again soon after.
    /// A third click starts over.
    fn is_double_click(&mut self, pane: PaneId, row: usize) -> bool {
        let now = Instant::now();
        let double = self
            .last_click
            .is_some_and(|(at, p, r)| p == pane && r == row && now.duration_since(at) <= DOUBLE_CLICK);
        self.last_click = (!double).then_some((now, pane, row));
        double
    }

    fn pane_mut(&mut self, pane: PaneId) -> &mut dyn Component {
        match pane {
            PaneId::Status => &mut self.status,
            PaneId::Branches => &mut self.branches,
            PaneId::Graph => &mut self.graph,
            PaneId::Details => &mut self.details,
        }
    }

    pub fn handle_key(&mut self, key: KeyCombo) {
        self.key(key);
        self.flush_details();
    }

    fn key(&mut self, combo: KeyCombo) {
        if self.error.is_none() && self.modal.is_none() && self.pane_key(combo) {
            return;
        }
        if self.error.is_some() {
            if matches!(combo.code, KeyCode::Esc | KeyCode::Enter) || combo == KeyCombo::char('q') {
                self.error = None;
                self.error_select = None;
            } else if combo == KeyCombo::char('c') || combo == KeyCombo::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
            {
                self.update(Action::CopySelection);
            }
            return;
        }
        if let Some(modal) = &mut self.modal {
            let outcome = modal.handle_key(combo);
            self.modal_outcome(outcome);
            return;
        }
        if self.show_help {
            self.help_key(combo);
            return;
        }
        if self.focused().wants_text_input() {
            let ctx = self.ctx.clone();
            self.focused_mut().on_text_key(combo, &ctx);
            return;
        }
        let ctx = self.ctx.clone();
        if self.focused_mut().on_key(combo, &ctx) {
            return;
        }
        let context = self.focused().context();
        if let Some(custom) = self.keymap.lookup_custom(context, combo) {
            let action = custom.action.clone();
            let _ = self.invoke_plugin_action(&action, "keybinding");
            return;
        }
        if let Some(cmd) = self.keymap.lookup(context, combo) {
            // The focused pane's own number zooms. Only as a key: a menu or
            // the palette asking for the pane just focuses it.
            let cmd = if cmd == self.focus.focus_command() {
                Command::Zoom
            } else {
                cmd
            };
            self.update(Action::Command(cmd));
        }
    }

    /// Acts on what the open modal made of a key or click.
    fn modal_outcome(&mut self, outcome: ModalOutcome) {
        self.handle_modal_outcome(outcome);
        self.preview_theme();
    }

    fn handle_modal_outcome(&mut self, outcome: ModalOutcome) {
        match outcome {
            ModalOutcome::Open => {}
            ModalOutcome::Cancelled => self.modal = None,
            ModalOutcome::Run(op) => {
                self.modal = None;
                self.update(Action::Run(op));
            }
            ModalOutcome::Command(cmd) => {
                self.modal = None;
                self.run_command(cmd);
            }
            ModalOutcome::Filter(filter) => {
                self.modal = None;
                self.set_graph_filter(filter);
            }
            ModalOutcome::GoToLine(line) => {
                self.modal = None;
                let ctx = self.ctx.clone();
                if let Some(view) = self.details.blame_mut() {
                    view.go_to_line(line, &ctx);
                }
            }
            ModalOutcome::Agent(req) => {
                self.modal = None;
                self.start_agent(req);
            }
            ModalOutcome::Theme(name) => {
                self.modal = None;
                self.pick_theme(name);
            }
            ModalOutcome::Font(family) => {
                self.modal = None;
                self.pick_font(family);
            }
            ModalOutcome::Alert(alert) => self.toggle_alert(alert),
            ModalOutcome::Next(modal) => self.modal = Some(*modal),
            ModalOutcome::PluginAction(action) => {
                self.modal = None;
                let _ = self.invoke_plugin_action(&action, "palette");
            }
            ModalOutcome::PluginPane(plugin, entry) => {
                self.modal = None;
                let req = PaneRequest {
                    focus: true,
                    ..Default::default()
                };
                if let Err(e) = self.open_pane(&plugin, &entry, req) {
                    self.error = Some(e);
                }
            }
        }
    }

    /// Typing narrows the help popup's list. The help key closes it while
    /// nothing is typed; other bound keys only count for quit. Tab switches
    /// to About, where typing does nothing and enter or the quit key closes it
    /// too.
    fn help_key(&mut self, combo: KeyCombo) {
        let ctrl_or_alt = combo.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let bound = self.keymap.lookup(Context::Global, combo);
        if matches!(combo.code, KeyCode::Tab | KeyCode::BackTab) {
            self.help_tab = self.help_tab.other();
            return;
        }
        if self.help_tab == HelpTab::About {
            match combo.code {
                KeyCode::Esc | KeyCode::Enter => self.show_help = false,
                _ if bound == Some(Command::Quit) && ctrl_or_alt => self.should_quit = true,
                _ if matches!(bound, Some(Command::Help | Command::Quit)) => self.show_help = false,
                _ => {}
            }
            return;
        }
        match combo.code {
            KeyCode::Esc => self.show_help = false,
            KeyCode::Backspace => {
                self.help_query.pop();
            }
            KeyCode::Char('u') if combo.modifiers.contains(KeyModifiers::CONTROL) => self.help_query.clear(),
            KeyCode::Char(_) if bound == Some(Command::Help) && self.help_query.is_empty() => self.show_help = false,
            KeyCode::Char(c) if !ctrl_or_alt => self.help_query.push(c),
            _ if bound == Some(Command::Quit) => self.should_quit = true,
            _ => {}
        }
    }

    /// The help popup's rows, narrowed to those matching the typed query.
    pub fn help_rows(&self) -> Vec<(String, &'static str)> {
        let q = &self.help_query;
        let mut rows = self.all_help_rows();
        rows.retain(|(keys, label)| matches_filter(label, q) || matches_filter(keys, q));
        rows
    }

    /// (keys, label) for the focused pane's bound commands, then the global ones.
    fn all_help_rows(&self) -> Vec<(String, &'static str)> {
        let context = self.focused().context();
        let zoom: &[Command] = if self.zooms { ZOOM_COMMANDS } else { &[] };
        let font: &[Command] = if self.chooses_fonts { &[Command::Font] } else { &[] };
        let alerts: &[Command] = if self.notifies { ALERT_COMMANDS } else { &[] };
        let sections: [(Context, &[Command]); 5] = [
            (context, self.focused().commands()),
            (Context::Global, ALL_GLOBAL),
            (Context::Global, zoom),
            (Context::Global, font),
            (Context::Global, alerts),
        ];
        let mut rows = Vec::new();
        for (i, (ctx, cmds)) in sections.into_iter().enumerate() {
            for cmd in cmds {
                let keys = self.keymap.keys_text(ctx, *cmd);
                if !keys.is_empty() {
                    let label = if i == 0 {
                        self.focused().label(*cmd)
                    } else {
                        cmd.label()
                    };
                    rows.push((keys.to_string(), label));
                }
            }
        }
        rows
    }

    /// How many rows the help popup has with nothing typed.
    pub fn all_help_row_count(&self) -> usize {
        let context = self.focused().context();
        let zoom: &[Command] = if self.zooms { ZOOM_COMMANDS } else { &[] };
        let font: &[Command] = if self.chooses_fonts { &[Command::Font] } else { &[] };
        let alerts: &[Command] = if self.notifies { ALERT_COMMANDS } else { &[] };
        let sections: [(Context, &[Command]); 5] = [
            (context, self.focused().commands()),
            (Context::Global, ALL_GLOBAL),
            (Context::Global, zoom),
            (Context::Global, font),
            (Context::Global, alerts),
        ];
        sections
            .iter()
            .map(|(ctx, cmds)| {
                cmds.iter()
                    .filter(|cmd| !self.keymap.keys_text(*ctx, **cmd).is_empty())
                    .count()
            })
            .sum()
    }

    pub fn update(&mut self, action: Action) {
        self.apply(action);
        self.flush_details();
    }

    fn apply(&mut self, action: Action) {
        // A tick only matters if plugins reloaded, the last frame showed the
        // cursor, a relative date drawn ("now", "5m") would read
        // differently, or the help bar is turning a spinner or fading a
        // notice. Word from a pane already closed (its process dies after)
        // changes nothing; anything else may change what's shown.
        let quiet = match &action {
            Action::Tick => true,
            Action::PaneOutput(id) | Action::PaneExited { id, .. } => !self.panes.iter().any(|p| p.id == *id),
            _ => false,
        };
        if !quiet {
            self.dirty = true;
        }
        match action {
            Action::Command(cmd) => self.run_command(cmd),
            Action::Tick => {
                self.ticks += 1;
                self.new_commits.release(self.ticks, LOCAL_COMMITS_HOLD);
                self.poll_theme();
                self.poll_background_fetch();
                if self.poll_plugins() || self.cursor_shown || self.dates_stale() || self.help_bar_moving() {
                    self.dirty = true;
                }
            }
            Action::Socket(call) => self.handle_call(call),
            Action::PluginFinished(log) => self.plugin_finished(log),
            Action::PaneOutput(id) => self.pane_output(id),
            Action::PaneExited { id, status } => self.pane_exited(id, status),
            Action::Notify(msg) => self.notice = Some(msg),
            Action::Error(msg) => self.error = Some(msg),
            Action::Copy(text) => {
                self.notice = Some(match text.lines().count() {
                    0 | 1 => format!("copied {text}"),
                    n => format!("copied {n} lines"),
                });
                self.clipboard = Some(text);
            }
            Action::SelectText { row, col, extend } => {
                if !extend {
                    self.focus = PaneId::Details;
                }
                self.details.select_text(row, col, extend);
            }
            Action::SelectError { at, extend } => self.select_error(at, extend),
            Action::SelectEnd => {
                self.details.end_selection();
                if let Some(sel) = &mut self.error_select {
                    sel.dragging = false;
                }
            }
            Action::CopySelection => {
                let text = match &self.error {
                    Some(message) => Some(
                        self.error_selection()
                            .filter(|s| !s.is_empty())
                            .map_or_else(|| message.clone(), |s| s.text()),
                    ),
                    None => self.details.selection().filter(|s| !s.is_empty()).map(|s| s.text()),
                };
                if let Some(text) = text {
                    self.update(Action::Copy(text));
                }
            }
            Action::NoticeClicked => {
                if self.notice_clickable() {
                    self.show_plugin_logs();
                }
            }
            Action::Refresh => {
                self.load_refs();
                self.load_status();
                self.load_graph();
            }
            Action::OpenInEditor(target) => self.open_in_editor(target),
            Action::EditSnapshot(Ok(snap)) => {
                self.notice = Some(format!(
                    "{} isn't in the working tree: opened a read-only copy from {}",
                    snap.path, snap.commit
                ));
                self.start_editor(&snap.file, snap.line);
            }
            Action::EditSnapshot(Err(e)) => self.error = Some(e),
            Action::QuickLookReady(Ok(file)) => self.quick_look = Some(file),
            Action::QuickLookReady(Err(e)) => self.error = Some(e),
            Action::AgentStarted(result) => self.agent_started(result),
            Action::EditorFinished(result) => {
                match result {
                    Ok(Some(code)) if code != 0 => self.notice = Some(format!("editor exited with status {code}")),
                    Ok(_) => {}
                    Err(e) => self.error = Some(e),
                }
                // Pick up the edits even when the watcher is off.
                self.apply(Action::Refresh);
            }
            Action::GraphBatch {
                generation,
                commits,
                drawn,
                done,
            } => self
                .graph
                .apply_drawn_batch(generation, commits, drawn, done, &self.ctx),
            Action::BranchHistoryLoaded { generation, history } => {
                self.graph.apply_history(generation, history, &self.ctx);
                self.history_finished(generation);
            }
            Action::GraphFailed { generation, error } => {
                self.graph.load_failed(generation);
                self.error = Some(error);
                self.history_finished(generation);
            }
            Action::GraphTipsChecked { generation, tips } => {
                // A newer load started after the change, so it shows it.
                if generation == self.graph.generation() {
                    if tips.is_some_and(|t| self.graph.same_tips(&t)) {
                        self.graph.reload_unchanged(&self.ctx);
                    } else {
                        self.load_graph();
                    }
                }
            }
            Action::ReloadGraph => self.load_graph(),
            Action::GraphRestarted { generation } => self.graph.restart(generation),
            Action::LoadMoreCommits => {
                self.graph_limit = self.graph_limit.saturating_add(self.config.graph.max_commits.max(1));
                self.load_more_commits();
            }
            Action::RefsLoaded(Ok(snapshot)) => {
                if std::mem::take(&mut self.select_head)
                    && let Some(oid) = snapshot.head.oid()
                {
                    self.graph.select_when_loaded(oid.to_string(), &self.ctx);
                }
                self.graph.set_refs(&snapshot);
                self.note_tips(&snapshot.refs, &snapshot.worktrees);
                let RefsSnapshot {
                    head,
                    refs,
                    branches,
                    base,
                    stashes,
                    worktrees,
                    ..
                } = *snapshot;
                self.branches.set_entries(branches, base, &refs, stashes, worktrees);
                self.check_merges();
                if self.branches.tab() == BranchTab::Worktrees {
                    self.count_worktree_changes();
                    self.measure_worktree_sizes(false);
                }
                self.head = Some(head);
                self.track_head();
                // Follow the focused branch if the list changed under it.
                if self.graph.focus.is_some() {
                    self.focus_branch(self.branches.focus());
                }
            }
            Action::BranchSelected(oid) => self.graph.select_when_loaded(oid, &self.ctx),
            Action::CountWorktreeChanges => {
                self.count_worktree_changes();
                self.measure_worktree_sizes(true);
            }
            Action::WorktreeSize(path, size) => {
                self.branches.set_worktree_size(path, size);
                self.worktree_sizing = self.worktree_sizing.saturating_sub(1);
                self.start_size_jobs();
                if self.worktree_sizing == 0 {
                    self.measure_worktree_sizes(false);
                }
            }
            Action::WorktreeChanges(counts) => {
                self.branches.set_worktree_changes(counts);
                let (_, again) = std::mem::take(&mut self.worktree_count);
                if again {
                    self.count_worktree_changes();
                }
            }
            Action::MergesChecked { base, tips, result } => {
                self.merge_checking = false;
                self.branches.set_merge_conflicts(&base, tips, result);
                self.check_merges();
            }
            Action::OpenWorktree(path) => self.open_worktree(path),
            Action::StashSelected(stash) => {
                if self.focus == PaneId::Branches {
                    self.show_stash(stash);
                }
            }
            Action::BranchFocused(focus) => self.focus_branch(focus),
            Action::OpenModal(modal) => self.modal = Some(modal),
            Action::Run(op) => self.run_op(op),
            Action::Checkout(plan) => self.checkout(plan),
            Action::UndoPlanned(planned) => self.undo_planned(planned),
            Action::Reset { target, display } => {
                let repo = self.repo.clone();
                self.ctx.spawn(move || loaders::plan_reset(repo, target, display));
            }
            Action::ResetPlanned { target, display, plan } => self.reset_planned(target, display, plan),
            Action::UpdateChecked(latest) => self.update_checked(latest),
            Action::BackgroundFetched(outcome) => self.background_fetched(outcome),
            Action::NewCommits(new) => {
                if !new.branches.is_empty() {
                    self.new_commits.arrived(new, self.ticks, LOCAL_COMMITS_HOLD);
                }
            }
            Action::OpDone { op, result, head } => self.op_done(op, result, head),
            Action::GoneFound(result) => self.gone_found(result),
            Action::BranchesDeleted { names, force, result } => self.branches_deleted(names, force, result),
            Action::StatusLoaded(Ok(status)) => {
                self.status.set_status(status);
                self.refresh_staging();
                if self.focus == PaneId::Status {
                    self.refresh_details(true);
                }
            }
            // The staging view steps files itself (`[` `]`) and reloads on
            // status changes; an announced file doesn't replace it.
            Action::FileSelected(entry) if self.details.stage().is_none() => self.show_file(entry, false),
            Action::FileSelected(_) => {}
            Action::FolderSelected { folder, entries } if self.details.stage().is_none() => {
                self.show_folder(folder, entries, false)
            }
            Action::FolderSelected { .. } => {}
            Action::RepoChanged { refs, status } => {
                if refs {
                    self.load_refs();
                    self.check_graph();
                }
                if status {
                    self.load_status();
                }
            }
            Action::RefsLoaded(Err(e)) | Action::StatusLoaded(Err(e)) => self.error = Some(e),
            Action::Reloaded { generation, result } => {
                let refs = matches!(*result, Action::RefsLoaded(_));
                let reload = if refs {
                    &mut self.refs_reload
                } else {
                    &mut self.status_reload
                };
                let (apply, next) = reload.finished(generation);
                if apply {
                    self.apply(*result);
                }
                if let Some(generation) = next {
                    if refs {
                        self.spawn_refs(generation);
                    } else {
                        self.spawn_status(generation);
                    }
                }
            }
            Action::CommitSelected(oid) => {
                if matches!(self.focus, PaneId::Graph | PaneId::Branches) {
                    self.show_commit(oid);
                }
            }
            Action::DetailsLoaded { subject, text, syntax } => {
                self.details.set_content(&subject, &text, syntax);
                match subject {
                    DetailsSubject::Commit(oid) => {
                        self.details_finished(0, |l| matches!(l, DetailsLoad::Commit(o) if *o == oid))
                    }
                    DetailsSubject::File(path) => {
                        self.details_finished(2, |l| matches!(l, DetailsLoad::File(e) if e.path == path))
                    }
                    DetailsSubject::Stash(oid) => {
                        self.details_finished(4, |l| matches!(l, DetailsLoad::Stash(s) if s.oid == oid))
                    }
                    DetailsSubject::Folder(path) => self.details_finished(
                        5,
                        |l| matches!(l, DetailsLoad::Folder { folder, .. } if *folder == path),
                    ),
                    _ => {}
                }
            }
            Action::CommitFilesLoaded { oid, header, files } => {
                match files {
                    Ok(files) => self.details.set_commit_files(&oid, &header, files, &self.ctx),
                    Err(e) => self.details.set_content(
                        &DetailsSubject::CommitFiles(oid.clone()),
                        &format!("{header}\n{e}"),
                        Vec::new(),
                    ),
                }
                self.details_finished(1, |l| matches!(l, DetailsLoad::CommitFiles(o) if *o == oid));
            }
            Action::CommitFileSelected { oid, file } => {
                if let Some(item) = self.file_diff_job.request((oid, file), false) {
                    self.spawn_file_diff(item);
                }
            }
            Action::CommitFileDiffLoaded {
                oid,
                path,
                text,
                syntax,
            } => {
                let ctx = self.ctx.clone();
                self.details.set_file_diff(&oid, &path, &text, syntax, &ctx);
                if let Some(next) = self.file_diff_job.finished(|(o, f)| *o == oid && f.path == path) {
                    self.spawn_file_diff(next);
                }
            }
            Action::StageDiffsLoaded {
                entry,
                unstaged,
                staged,
                syntax,
            } => {
                let path = entry.path.clone();
                self.details.set_stage_diffs(entry, unstaged, staged, syntax);
                self.details_finished(3, |l| matches!(l, DetailsLoad::Stage(e) if e.path == path));
            }
            Action::LoadBlame { id, rev, path } => {
                let repo = self.repo.clone();
                let highlight = self.config.syntax;
                self.ctx
                    .spawn(move || loaders::load_blame(repo, id, rev, path, highlight));
            }
            Action::BlameLoaded {
                id,
                result,
                syntax,
                changed,
                recency,
            } => {
                let ctx = self.ctx.clone();
                if let Some(view) = self.details.blame_mut() {
                    view.set_blame(id, result, syntax, changed, recency, &ctx);
                }
            }
            Action::StepBlame { id, rev, path, newest } => {
                let repo = self.repo.clone();
                self.ctx.spawn(move || loaders::step_blame(repo, id, rev, path, newest));
            }
            Action::BlameStepped { id, version } => {
                let ctx = self.ctx.clone();
                if let Some(view) = self.details.blame_mut() {
                    view.set_version(id, version, &ctx);
                }
            }
            Action::LoadCommitMessage(oid) => {
                let repo = self.repo.clone();
                self.ctx.spawn(move || loaders::load_commit_message(repo, oid));
            }
            Action::CommitMessageLoaded { oid, body } => {
                if let Some(view) = self.details.blame_mut() {
                    view.set_message(&oid, body);
                }
            }
            Action::FilterChoicesLoaded { tab, choices } => {
                if let Some(Modal::Filter(panel)) = &mut self.modal {
                    panel.set_choices(tab, choices);
                }
            }
        }
    }

    /// Keeps the tips of a refs load, and with `[ui] notifications` on
    /// counts the commits on the branches that moved, as `[ui.alerts]`
    /// picks. The branch checked out here doesn't count while this window
    /// is the one moving it.
    fn note_tips(&mut self, refs: &[tt_git_core::GitRef], worktrees: &[tt_git_core::Worktree]) {
        let tips = Tips::of(refs, worktrees);
        let skip_head = self.own_head_move.is_some();
        if self
            .own_head_move
            .is_some_and(|after| self.refs_reload.applied() >= after)
        {
            self.own_head_move = None;
        }
        let Some(before) = self.tips.replace(tips.clone()) else {
            return;
        };
        let ui = &self.config.ui;
        let watch = Watch {
            remote: ui.alerts_on(Alert::RemoteCommits),
            local: ui.alerts_on(Alert::LocalCommits),
            skip_head,
        };
        if !watch.remote && !watch.local {
            return;
        }
        let moved = tips.moved_since(&before, watch);
        if moved.is_empty() {
            return;
        }
        let repo = self.repo.clone();
        let before = before.all().to_vec();
        self.ctx.spawn(move || new_commits::count_job(repo, moved, before));
    }

    /// Reloads refs, after the load running now if there is one.
    fn load_refs(&mut self) {
        if let Some(generation) = self.refs_reload.request() {
            self.spawn_refs(generation);
        }
    }

    fn spawn_refs(&mut self, generation: u64) {
        let repo = self.repo.clone();
        let config = self.config.branches.clone();
        let done = self.ctx.spawn_watched(move || Action::Reloaded {
            generation,
            result: Box::new(loaders::load_refs(repo, config)),
        });
        self.refs_reload.started(generation, done);
    }

    /// Reloads the status, after the load running now if there is one.
    fn load_status(&mut self) {
        if let Some(generation) = self.status_reload.request() {
            self.spawn_status(generation);
        }
    }

    fn spawn_status(&mut self, generation: u64) {
        let repo = self.repo.clone();
        let done = self.ctx.spawn_watched(move || Action::Reloaded {
            generation,
            result: Box::new(loaders::load_status(repo)),
        });
        self.status_reload.started(generation, done);
    }

    /// Whether a relative date on screen would read differently now.
    fn dates_stale(&self) -> bool {
        let now = self.clock.now();
        (self.pane_area(PaneId::Graph).is_some() && self.graph.dates_stale(now))
            || (self.pane_area(PaneId::Branches).is_some() && self.branches.dates_stale(now))
    }

    fn load_graph(&mut self) {
        let load = self.graph.begin_load();
        self.graph.limit = self.graph_limit;
        let limit = self.graph_limit;
        if let Some(focus) = self.graph.focus.clone() {
            // Histories don't stream, so can't stop early: run one at a
            // time, skipping those replaced while waiting.
            let history = HistoryLoad { load, focus, limit };
            if let Some(history) = self.history_job.request(history, false) {
                self.spawn_history(history);
            }
            return;
        }
        let repo = self.repo.clone();
        let scope = self.graph.scope;
        let filter = self.graph.log_filter();
        let order = self.graph.order;
        self.ctx
            .spawn_streaming(move |ctx| loaders::load_graph(repo, scope, None, filter, order, load, limit, None, ctx));
    }

    /// Loads up to the raised limit: only the commits after those shown
    /// when it can, otherwise all of them again.
    fn load_more_commits(&mut self) {
        let Some((load, skip, tips)) = self.graph.begin_more() else {
            self.load_graph();
            return;
        };
        self.graph.limit = self.graph_limit;
        let limit = self.graph_limit;
        let repo = self.repo.clone();
        let scope = self.graph.scope;
        let filter = self.graph.log_filter();
        let order = self.graph.order;
        let from = Some(loaders::Continue { skip, tips });
        self.ctx
            .spawn_streaming(move |ctx| loaders::load_graph(repo, scope, None, filter, order, load, limit, from, ctx));
    }

    fn spawn_history(&mut self, history: HistoryLoad) {
        if !history.load.is_current() {
            return;
        }
        let repo = self.repo.clone();
        let scope = self.graph.scope;
        let filter = self.graph.log_filter();
        let ctx = self.ctx.clone();
        let order = self.graph.order;
        let HistoryLoad { load, focus, limit } = history.clone();
        let done = self.ctx.spawn_watched(move || {
            loaders::load_graph(repo, scope, Some(focus), filter, order, load, limit, None, &ctx)
        });
        self.history_job.started(history, done);
    }

    /// Graph load `generation` ended; starts the history waiting on it.
    fn history_finished(&mut self, generation: u64) {
        if let Some(next) = self.history_job.finished(|h| h.load.generation() == generation) {
            self.spawn_history(next);
        }
    }

    /// After refs changed: reloads the graph unless what it walks from is
    /// the same as for its current load. Focused histories and loads that
    /// haven't noted that (yet) reload as always.
    fn check_graph(&mut self) {
        if self.graph.focus.is_some() || !self.graph.has_tips() {
            self.load_graph();
            return;
        }
        let repo = self.repo.clone();
        let scope = self.graph.scope;
        let base_lane = self.graph.base_lane;
        let generation = self.graph.generation();
        self.ctx
            .spawn(move || loaders::graph_tips(repo, scope, base_lane, generation));
    }

    /// Opens the graph's filter panel and loads the authors and files it lists.
    fn open_graph_filter(&mut self) {
        let folder = self.repo.start_prefix().map(str::to_string);
        self.modal = Some(Modal::Filter(Box::new(FilterPanel::new(
            self.graph.filter.clone(),
            folder,
        ))));
        let repo = self.repo.clone();
        self.ctx.spawn(move || loaders::load_filter_authors(repo));
        let repo = self.repo.clone();
        self.ctx.spawn(move || loaders::load_filter_files(repo));
    }

    /// What `tab` steps through in the `/` prompt: config.toml's list, or
    /// the subject prefixes used most in the newest commits the unfiltered
    /// graph has loaded.
    fn message_presets(&mut self) -> Vec<String> {
        if let Some(presets) = &self.config.graph.message_presets {
            return presets.clone();
        }
        let unfiltered = self.graph.filter.is_empty() && self.graph.focus.is_none();
        if unfiltered || self.message_presets.is_none() {
            let summaries = self.graph.commits().iter().take(PRESET_COMMITS).map(|c| &*c.summary);
            self.message_presets = Some(message_prefixes(summaries, PRESET_COUNT));
        }
        self.message_presets.clone().unwrap_or_default()
    }

    /// Narrows the graph to `filter`'s commits (leaving a focused branch,
    /// which the filter doesn't apply to), or shows them all again.
    fn set_graph_filter(&mut self, filter: LogFilter) {
        if self.graph.filter == filter && self.graph.focus.is_none() {
            return;
        }
        self.graph.filter = filter;
        self.graph.focus = None;
        self.sync_status_folder();
        self.load_graph();
    }

    /// Status narrows to the folder tt-git was started in exactly when the
    /// graph is filtered to it.
    fn sync_status_folder(&mut self) {
        let folder = self
            .repo
            .start_prefix()
            .filter(|f| self.graph.filter.path.as_deref() == Some(*f))
            .map(str::to_string);
        self.status.set_folder(folder);
        if self.focus == PaneId::Status {
            self.status.announce(&self.ctx);
        }
    }

    /// `` ` `` in Status: lists the files as a folder tree or flat, and
    /// saves the choice as `status.tree` in config.toml.
    fn toggle_status_tree(&mut self) {
        let tree = !self.status.tree();
        self.status.set_tree(tree);
        self.config.status.tree = tree;
        self.status.announce(&self.ctx);
        let view = if tree { "tree" } else { "flat list" };
        match self.save_setting("status", "tree", &tree.to_string()) {
            None => self.notice = Some(format!("status as a {view}")),
            Some(Ok(path)) => self.notice = Some(format!("status as a {view}, saved to {}", path.display())),
            Some(Err(e)) => self.error = Some(format!("couldn't save the status view to {e}")),
        }
    }

    /// `O` in the graph: lists the commits in topological or date order,
    /// reloads them and saves the choice as `graph.order` in config.toml.
    fn toggle_graph_order(&mut self) {
        let order = self.graph.order.toggled();
        self.graph.order = order;
        self.config.graph.order = order;
        self.load_graph();
        let view = match order {
            LogOrder::Topo => "topological order",
            LogOrder::Date => "date order",
        };
        match self.save_setting("graph", "order", &format!("\"{}\"", order.key())) {
            None => self.notice = Some(format!("graph in {view}")),
            Some(Ok(path)) => self.notice = Some(format!("graph in {view}, saved to {}", path.display())),
            Some(Err(e)) => self.error = Some(format!("couldn't save the graph order to {e}")),
        }
    }

    /// `B` in the graph: keeps the first lane for the base branch, or gives
    /// it to whichever branch comes first, and saves the choice as
    /// `graph.base_lane` in config.toml.
    fn toggle_base_lane(&mut self) {
        let on = !self.graph.base_lane;
        self.graph.base_lane = on;
        self.config.graph.base_lane = on;
        self.load_graph();
        let view = if on {
            "base branch in its own lane"
        } else {
            "base branch in any lane"
        };
        match self.save_setting("graph", "base_lane", &on.to_string()) {
            None => self.notice = Some(view.to_string()),
            Some(Ok(path)) => self.notice = Some(format!("{view}, saved to {}", path.display())),
            Some(Err(e)) => self.error = Some(format!("couldn't save the base branch's lane to {e}")),
        }
    }

    /// Sets `key` in `[table]` of config.toml to the TOML value `value`,
    /// keeping the rest of the file. `None` when there's no config file to
    /// save to (tests); the error names the file.
    fn save_setting(&self, table: &str, key: &str, value: &str) -> Option<Result<std::path::PathBuf, String>> {
        self.edit_config(|text| crate::config::set_in_table(text, table, key, value))
    }

    /// Takes `key` out of `[table]` in config.toml, as
    /// [`save_setting`](Self::save_setting) sets it.
    fn remove_setting(&self, table: &str, key: &str) -> Option<Result<std::path::PathBuf, String>> {
        self.edit_config(|text| crate::config::remove_in_table(text, table, key))
    }

    /// Rewrites config.toml (empty if there's none yet) with `edit`.
    fn edit_config(&self, edit: impl FnOnce(&str) -> String) -> Option<Result<std::path::PathBuf, String>> {
        let path = self.themes.as_ref().and_then(|t| t.config_path.clone())?;
        let saved = match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e),
        }
        .and_then(|text| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, edit(&text))
        });
        Some(match saved {
            Ok(()) => Ok(path),
            Err(e) => Err(format!("{}: {e}", path.display())),
        })
    }

    /// Narrows the graph (keeping any author filter) and Status to the
    /// folder tt-git was started in, or widens them again.
    fn toggle_folder_filter(&mut self) {
        let Some(folder) = self.repo.start_prefix().map(str::to_string) else {
            self.notice = Some(
                "no folder to narrow to: tt-git was started at the repository root (f filters by any folder)".into(),
            );
            return;
        };
        let mut filter = self.graph.filter.clone();
        filter.path = if filter.path.as_deref() == Some(folder.as_str()) && self.graph.focus.is_none() {
            None
        } else {
            Some(folder)
        };
        self.set_graph_filter(filter);
    }

    /// Shows only `focus`'s history in the graph (with its tip selected), or
    /// the whole graph again.
    fn focus_branch(&mut self, focus: Option<BranchFocus>) {
        if self.graph.focus == focus {
            return;
        }
        let tip = focus.as_ref().map(|f| f.tip.clone());
        self.graph.focus = focus;
        self.load_graph();
        if let Some(tip) = tip {
            self.graph.select_when_loaded(tip, &self.ctx);
        }
    }

    fn run_op(&mut self, op: GitOp) {
        if let GitOp::Checkout { plan, .. } = &op
            && self.checkout_elsewhere(plan)
        {
            return;
        }
        let label = op.label();
        let (doing, done) = self.describe_op(&op);
        // A second pull, push or fetch would only race the first.
        if matches!(
            op,
            GitOp::Push
                | GitOp::Pull
                | GitOp::FetchAll
                | GitOp::PruneGone
                | GitOp::PushTag { .. }
                | GitOp::PushBranch { .. }
                | GitOp::FastForward { .. }
        ) && self.busy.iter().any(|b| b.label == label)
        {
            let verb = doing.split(' ').next().unwrap_or_default();
            self.renew_notice(format!("already {verb}"));
            return;
        }
        if matches!(op, GitOp::ApplyPatch { .. })
            && let Some(view) = self.details.stage_mut()
        {
            view.mark_applying();
        }
        if matches!(op, GitOp::Undo { .. }) {
            self.undo_pending = true;
        }
        if moves_head(&op) {
            self.own_head_move = Some(u64::MAX);
        }
        // The help bar shows it running from here on.
        self.notice = None;
        self.busy.push(Busy {
            label,
            doing,
            done,
            since: self.ticks,
            network: taskbar::is_network(&op),
            moves_head: moves_head(&op),
        });
        if matches!(op, GitOp::FetchAll) && self.join_background_fetch() {
            return;
        }
        if let GitOp::SelfUpdate { tag } = op {
            self.ctx.spawn_streaming(move |ctx| loaders::self_update(ctx, tag));
            return;
        }
        let repo = self.repo.clone();
        match op {
            GitOp::PruneGone => self.ctx.spawn(move || loaders::prune_gone(repo)),
            GitOp::DeleteBranches { names, force } => {
                self.ctx.spawn(move || loaders::delete_branches(repo, names, force))
            }
            op => self.ctx.spawn(move || loaders::run_op(repo, op)),
        }
    }

    /// What the help bar says while `op` runs and once it's done. Pulls,
    /// pushes and fetches say where they go; anything else is its label.
    fn describe_op(&self, op: &GitOp) -> (String, String) {
        let branch = self.status.status().map(|s| &s.branch);
        let head = branch.and_then(|b| b.head.as_deref());
        let upstream = branch.and_then(|b| b.upstream.as_deref());
        let both = |doing: &str, done: &str, what: String| {
            if what.is_empty() {
                (doing.to_string(), done.to_string())
            } else {
                (format!("{doing} {what}"), format!("{done} {what}"))
            }
        };
        match op {
            GitOp::Push => {
                let what = match (head, upstream) {
                    (Some(head), Some(up)) => format!("{head} → {up}"),
                    (Some(head), None) => head.to_string(),
                    _ => String::new(),
                };
                both("pushing", "pushed", what)
            }
            GitOp::Pull => {
                let what = match (head, upstream) {
                    (Some(head), Some(up)) => format!("{up} into {head}"),
                    _ => String::new(),
                };
                both("pulling", "pulled", what)
            }
            GitOp::FetchAll | GitOp::PruneGone => both("fetching", "fetched", "all remotes".into()),
            GitOp::FastForward { name, upstream } => {
                both("fast-forwarding", "fast-forwarded", format!("{name} to {upstream}"))
            }
            GitOp::PushTag { name } => both("pushing", "pushed", format!("tag {name}")),
            GitOp::PushBranch { name, upstream } => {
                let what = match upstream {
                    Some(up) => format!("{name} → {up}"),
                    None => name.clone(),
                };
                both("pushing", "pushed", what)
            }
            _ => (op.label(), op.label()),
        }
    }

    /// The running operations as the help bar shows them: the spinner, what
    /// one is doing (just the verbs of several), and for how long once it's
    /// been a second.
    fn busy_line(&self) -> Option<String> {
        let first = self.busy.first()?;
        let doing = if self.busy.len() == 1 {
            first.doing.clone()
        } else {
            let verbs: Vec<_> = self
                .busy
                .iter()
                .map(|b| b.doing.split(' ').next().unwrap_or_default())
                .collect();
            verbs.join(" · ")
        };
        let spinner = SPINNER[(self.ticks % SPINNER.len() as u64) as usize];
        let secs = (self.ticks - first.since) / TICKS_PER_SEC;
        Some(if secs >= 1 {
            format!("{spinner} {doing}  {secs}s")
        } else {
            format!("{spinner} {doing}")
        })
    }

    /// Shows `notice` as new even if the same text is showing already, so a
    /// second `✓ pushed …` turns green again.
    fn renew_notice(&mut self, notice: String) {
        self.notice = Some(notice);
        self.notice_drawn.0 = None;
    }

    /// Ticks since the notice on screen was first drawn.
    fn notice_age(&self) -> u64 {
        self.ticks - self.notice_drawn.1
    }

    /// The help bar changes from one tick to the next: a spinner is
    /// turning, or a fresh `✓` notice has yet to fade.
    fn help_bar_moving(&self) -> bool {
        !self.busy.is_empty()
            || self.notice.as_deref().is_some_and(|n| n.starts_with('✓')) && self.notice_age() <= SUCCESS_FADE
    }

    /// Checks out `plan`, or with uncommitted changes asks to stash them first.
    fn checkout(&mut self, plan: CheckoutPlan) {
        if self.checkout_elsewhere(&plan) {
            return;
        }
        let changed = self.status.all_entries().len();
        if changed == 0 {
            self.run_op(GitOp::Checkout { plan, stash: false });
            return;
        }
        let target = match &plan {
            CheckoutPlan::Local(name) | CheckoutPlan::Track { name, .. } => name.clone(),
            CheckoutPlan::Detach(oid) => format!("{} (detached HEAD)", &oid[..oid.len().min(7)]),
        };
        let files = if changed == 1 {
            "1 file has".to_string()
        } else {
            format!("{changed} files have")
        };
        self.modal = Some(Modal::confirm(
            "Uncommitted changes",
            format!(
                "{files} uncommitted changes.\nStash them and check out {target}?\n\n\
                 They stay on the branches pane's Stash tab to pop back later."
            ),
            GitOp::Checkout { plan, stash: true },
        ));
    }

    /// When another worktree has `plan`'s branch checked out, opens that
    /// worktree in place of a checkout git would refuse, as lazygit does,
    /// and says so. True if it was handled here.
    fn checkout_elsewhere(&mut self, plan: &CheckoutPlan) -> bool {
        let CheckoutPlan::Local(name) = plan else {
            return false;
        };
        let Some((wt, shown)) = self.branches.worktree_with_branch(name) else {
            return false;
        };
        if wt.prunable.is_some() {
            self.notice = Some(format!(
                "{name} is checked out in {shown}, whose folder is gone (d on the Worktrees tab drops it)"
            ));
            return true;
        }
        let (path, shown) = (wt.path.clone(), shown.to_string());
        self.open_worktree(path);
        if self.reopen.is_some() {
            self.notice = Some(format!("{name} is checked out in {shown}; opening it…"));
        }
        true
    }

    /// Checks the next batch of branches and worktrees not yet checked for
    /// conflicts with the base branch, unless a check is running (it looks
    /// for more when it's done).
    fn check_merges(&mut self) {
        if self.merge_checking || !self.config.branches.check_merges {
            return;
        }
        let Some((base, tips)) = self.branches.unchecked_merges(MERGE_CHECK_BATCH) else {
            return;
        };
        self.merge_checking = true;
        let repo = self.repo.clone();
        self.ctx.spawn(move || loaders::check_merges(repo, base, tips));
    }

    /// Counts each worktree's changed files in the background, after the
    /// count running now if there is one.
    fn count_worktree_changes(&mut self) {
        if self.worktree_count.0 {
            self.worktree_count.1 = true;
            return;
        }
        self.worktree_count = (true, false);
        let repo = self.repo.clone();
        let worktrees = self.branches.countable_worktree_heads();
        let base = self.branches.base().map(|b| b.base_ref.clone());
        self.ctx
            .spawn(move || loaders::count_worktree_changes(repo, worktrees, base));
    }

    /// Measures each worktree's disk space in the background, one job per
    /// worktree so the quick ones show while a big one is still walked:
    /// `again` even if the same worktrees were measured before, else only
    /// when the list changed. One round at a time; when it's done the list
    /// is checked again.
    fn measure_worktree_sizes(&mut self, again: bool) {
        let paths = self.branches.countable_worktrees();
        if self.worktree_sizing > 0 || !self.worktree_size_queue.is_empty() || (!again && paths == self.worktree_sized)
        {
            return;
        }
        self.worktree_size_queue = paths
            .iter()
            .rev()
            .map(|path| {
                let nested = paths
                    .iter()
                    .filter(|p| *p != path && p.starts_with(path))
                    .cloned()
                    .collect();
                (path.clone(), nested)
            })
            .collect();
        self.worktree_sized = paths;
        self.start_size_jobs();
    }

    /// Starts measuring queued worktrees, at most [`SIZE_JOBS`] at a time.
    fn start_size_jobs(&mut self) {
        while self.worktree_sizing < SIZE_JOBS
            && let Some((path, nested)) = self.worktree_size_queue.pop()
        {
            self.worktree_sizing += 1;
            self.ctx.spawn(move || loaders::measure_worktree_size(path, nested));
        }
    }

    /// Quits so the worktree at `path` can be opened in its place, unless a
    /// git write is still running here or it isn't a repository.
    fn open_worktree(&mut self, path: std::path::PathBuf) {
        if let Some(op) = self.busy.first() {
            self.notice = Some(format!("wait for {} to finish first", op.label));
            return;
        }
        match Repo::discover(&path, self.repo.git()) {
            Ok(repo) => {
                tracing::info!("opening worktree {}", repo.root().display());
                self.notice = Some(format!("opening {}…", repo.name()));
                self.reopen = Some(repo);
                self.should_quit = true;
            }
            Err(e) => self.error = Some(format!("can't open {}:\n{e}", path.display())),
        }
    }

    /// Works out the next undo step in the background.
    fn plan_undo(&mut self) {
        if self.undo_pending {
            return;
        }
        self.undo_pending = true;
        let repo = self.repo.clone();
        self.ctx.spawn(move || loaders::plan_undo(repo));
    }

    /// Takes a planned undo step, asking first if there are
    /// uncommitted changes it would otherwise put at risk.
    fn undo_planned(&mut self, planned: Result<Result<UndoStep, NoStep>, String>) {
        self.undo_pending = false;
        let step = match planned {
            Ok(Ok(step)) => step,
            Ok(Err(none)) if none.is_notice() => {
                self.notice = Some(none.message());
                return;
            }
            Ok(Err(none)) => {
                self.notice = None;
                self.error = Some(none.message());
                return;
            }
            Err(err) => {
                self.notice = None;
                self.error = Some(format!("reading the reflog failed:\n{err}"));
                return;
            }
        };
        let changed = self.status.all_entries().len();
        // Undoing a commit only moves the branch, so there's
        // nothing to ask about.
        if changed == 0 || !step.target.touches_worktree() {
            self.run_op(GitOp::Undo { step, stash: false });
            return;
        }
        let files = if changed == 1 {
            "1 file has".to_string()
        } else {
            format!("{changed} files have")
        };
        let target = step.target.display();
        let message = if step.target.is_switch() {
            format!(
                "{files} uncommitted changes.\nStash them and {}, switching to {target}?\n\n\
                 They stay on the branches pane's Stash tab to pop back later.",
                step.label()
            )
        } else {
            format!(
                "{files} uncommitted changes.\nStash them, {} (reset to {target}), and put them back?\n\n\
                 If they don't go back cleanly, they stay on the branches pane's Stash tab.",
                step.label()
            )
        };
        self.modal = Some(Modal::confirm(
            "Uncommitted changes",
            message,
            GitOp::Undo { step, stash: true },
        ));
    }

    /// Asks how to reset to `target`: soft, mixed or hard. Hard asks again,
    /// saying what it throws away.
    fn reset_planned(&mut self, target: String, display: String, plan: Result<ResetPlan, String>) {
        let plan = match plan {
            Ok(plan) => plan,
            Err(err) => {
                self.notice = None;
                self.error = Some(format!(
                    "can't reset to {display}:
{err}"
                ));
                return;
            }
        };
        let branch = plan.branch.clone().unwrap_or_else(|| "HEAD".into());
        let op = |mode| GitOp::Reset {
            target: target.clone(),
            display: display.clone(),
            mode,
        };
        let undo = self
            .keymap
            .display_key_text(Context::Global, Command::Undo)
            .map_or_else(|| "undo".to_string(), |key| format!("undo ({key})"));
        let confirm = Modal::confirm(
            "Hard reset",
            hard_reset_message(&plan, &branch, &display, &undo),
            op(ResetMode::Hard),
        );
        let item = |label: &str, hint: &str, target| PaletteItem {
            label: label.into(),
            hint: hint.into(),
            target,
        };
        let items = vec![
            item(
                "Soft: keep the changes, staged",
                "--soft",
                PaletteTarget::Op(op(ResetMode::Soft)),
            ),
            item(
                "Mixed: keep the changes, unstaged",
                "--mixed",
                PaletteTarget::Op(op(ResetMode::Mixed)),
            ),
            item(
                "Hard: throw the changes away",
                "--hard",
                PaletteTarget::Modal(Box::new(confirm)),
            ),
        ];
        // Mixed is git's default.
        self.modal = Some(Modal::picker(format!("Reset {branch} to {display}"), items, 1));
    }

    /// Looks up the latest tt-git release in the background, unless this
    /// binary can't be updated (a cargo build, say).
    fn check_update(&mut self) {
        if self.update_checking || self.busy.iter().any(|b| b.label.starts_with("update tt-git")) {
            return;
        }
        if let Err(e) = tt_git_core::update::current_install_dir() {
            self.error = Some(format!("can't update tt-git:\n{e}"));
            return;
        }
        self.update_checking = true;
        self.notice = Some("checking for a tt-git update…".into());
        self.ctx.spawn(loaders::check_update);
    }

    /// Offers to install the latest release when it's newer than this one.
    fn update_checked(&mut self, latest: Result<String, String>) {
        self.update_checking = false;
        let current = tt_git_core::update::CURRENT_VERSION;
        match latest {
            Ok(tag) if tt_git_core::update::is_newer(&tag, current) => {
                self.notice = None;
                self.modal = Some(Modal::confirm(
                    "Update tt-git",
                    format!(
                        "tt-git {tag} is out (you have {current}).\nDownload and install it now?\n\n\
                         Restart tt-git afterwards to use it."
                    ),
                    GitOp::SelfUpdate { tag },
                ));
            }
            Ok(_) => self.notice = Some(format!("tt-git {current} is up to date")),
            Err(e) => {
                self.notice = None;
                self.error = Some(format!("checking for a tt-git update failed:\n{e}"));
            }
        }
    }

    /// Takes `op` off the help bar's running list, returning what to say
    /// now it's done.
    fn finish_busy(&mut self, op: &GitOp) -> String {
        let label = op.label();
        match self.busy.iter().position(|b| b.label == label) {
            Some(pos) => self.busy.remove(pos).done,
            None => label,
        }
    }

    /// [`GitOp::PruneGone`] fetched: asks to delete the branches whose
    /// upstream is gone, or says there are none.
    fn gone_found(&mut self, result: Result<GoneBranches, String>) {
        let done = self.finish_busy(&GitOp::PruneGone);
        match result {
            Ok(gone) => {
                self.op_event(&GitOp::FetchAll, None);
                let kept = match &gone.checked_out[..] {
                    [] => String::new(),
                    [name] => format!("{name} is gone too, but it's checked out, so it stays.\n\n"),
                    names => format!(
                        "{} are gone too, but they're checked out, so they stay.\n\n",
                        names.join(", ")
                    ),
                };
                if gone.deletable.is_empty() {
                    let none = if gone.checked_out.is_empty() {
                        "no branches with a gone upstream".to_string()
                    } else {
                        format!(
                            "only checked-out branches have a gone upstream: {}",
                            gone.checked_out.join(", ")
                        )
                    };
                    self.renew_notice(format!("✓ {done}; {none}"));
                } else {
                    let count = match gone.deletable.len() {
                        1 => "this local branch".to_string(),
                        n => format!("these {n} local branches"),
                    };
                    self.notice = None;
                    self.modal = Some(Modal::confirm(
                        "Delete gone branches",
                        format!(
                            "Their upstream was deleted on the remote. Delete {count} (git branch -d)?\n\n{}\n\n\
                             {kept}(If any are not fully merged you will be asked to force-delete.)",
                            name_list(&gone.deletable)
                        ),
                        GitOp::DeleteBranches {
                            names: gone.deletable,
                            force: false,
                        },
                    ));
                }
            }
            Err(err) => {
                self.job_failed(&GitOp::PruneGone);
                self.notice = None;
                self.error = Some(format!("{} failed:\n{err}", GitOp::PruneGone.label()));
            }
        }
        self.update(Action::Refresh);
    }

    /// [`GitOp::DeleteBranches`] finished: asks to force-delete the ones
    /// git kept as not fully merged, and reports any it refused otherwise.
    fn branches_deleted(&mut self, names: Vec<String>, force: bool, result: BranchDeletes) {
        self.finish_busy(&GitOp::DeleteBranches { names, force });
        for name in &result.deleted {
            self.op_event(
                &GitOp::DeleteBranch {
                    name: name.clone(),
                    force,
                },
                None,
            );
        }
        let deleted = match result.deleted.len() {
            0 => None,
            1 => Some(format!("deleted branch {}", result.deleted[0])),
            n => Some(format!("deleted {n} branches")),
        };
        self.notice = deleted.as_ref().map(|d| format!("✓ {d}"));
        self.notice_drawn.0 = None;
        if !result.failed.is_empty() {
            let lines: Vec<_> = result
                .failed
                .iter()
                .map(|(name, err)| format!("{name}: {err}"))
                .collect();
            self.error = Some(format!("Couldn't delete:\n{}", lines.join("\n")));
        } else if !result.unmerged.is_empty() {
            let (these, them) = match result.unmerged.len() {
                1 => ("This branch is".to_string(), "it"),
                n => (format!("These {n} branches are"), "them"),
            };
            let so_far = deleted.map(|d| format!("{}.\n\n", capitalize(&d))).unwrap_or_default();
            self.modal = Some(Modal::confirm(
                "Force delete?",
                format!(
                    "{so_far}{these} not fully merged:\n\n{}\n\n\
                     Delete {them} anyway (git branch -D)? Commits only on {them} are lost.",
                    name_list(&result.unmerged)
                ),
                GitOp::DeleteBranches {
                    names: result.unmerged,
                    force: true,
                },
            ));
        }
        self.update(Action::Refresh);
    }

    fn op_done(&mut self, op: GitOp, result: Result<String, String>, head: Option<String>) {
        let label = op.label();
        let done = self.finish_busy(&op);
        // Loads from here on see what it did.
        if moves_head(&op) && !self.busy.iter().any(|b| b.moves_head) {
            self.own_head_move = Some(self.refs_reload.requested() + 1);
        }
        if result.is_err() {
            self.job_failed(&op);
        }
        // Nothing in the repository changed.
        if let (GitOp::SelfUpdate { tag }, Ok(_)) = (&op, &result) {
            self.notice = Some(format!("✓ installed tt-git {tag}; restart tt-git to use it"));
            return;
        }
        // The fetch may still have updated the remote-tracking branch.
        if let (GitOp::FastForward { name, .. }, Ok(out)) = (&op, &result)
            && out == FAST_FORWARD_UP_TO_DATE
        {
            self.renew_notice(format!("{name} is already up to date"));
            self.update(Action::Refresh);
            return;
        }
        if matches!(op, GitOp::Undo { .. }) {
            self.undo_pending = false;
        }
        // The range was applied, or stopped on a conflict.
        if matches!(op, GitOp::CherryPick { .. }) {
            self.graph.clear_range();
        }
        // The step was taken, but the stashed changes didn't go back.
        let kept =
            matches!(&result, Err(err) if matches!(op, GitOp::Undo { .. }) && err.starts_with(UNDO_CHANGES_KEPT));
        if (result.is_ok() || kept)
            && matches!(
                op,
                GitOp::Commit { .. }
                    | GitOp::Checkout { .. }
                    | GitOp::CreateBranch { worktree: false, .. }
                    | GitOp::Pull
                    | GitOp::Merge { .. }
                    | GitOp::Rebase { .. }
                    | GitOp::CherryPick { .. }
                    | GitOp::Revert { .. }
                    | GitOp::Continue(_)
                    | GitOp::Abort(_)
                    | GitOp::StashBranch { .. }
                    | GitOp::Undo { .. }
                    | GitOp::Reset { .. }
            )
        {
            self.select_head = true;
        }
        if result.is_ok() {
            self.op_event(&op, head.as_deref());
        }
        match result {
            Ok(_) => {
                self.renew_notice(format!("✓ {done}"));
                // The worktree that held the branch is gone; now git lets it go.
                if let GitOp::RemoveWorktree {
                    branch: Some(branch),
                    delete_branch: true,
                    ..
                } = &op
                {
                    self.update(Action::Run(GitOp::DeleteBranch {
                        name: branch.clone(),
                        force: false,
                    }));
                }
            }
            Err(err) => match op {
                GitOp::DeleteBranch { name, .. } if err.contains("used by worktree") => {
                    self.notice = None;
                    self.error = Some(format!(
                        "{label} failed:\n{name} is checked out in another worktree, and git won't delete \
                         a branch a worktree is using.\n\
                         Press d on it again to remove that worktree and then the branch, \
                         or check out another branch in that worktree.\n\n{err}"
                    ));
                }
                GitOp::DeleteBranch { name, force: false } if err.contains("not fully merged") => {
                    self.notice = None;
                    self.modal = Some(Modal::confirm(
                        "Force delete?",
                        format!("{name} is not fully merged. Delete it anyway (git branch -D)?"),
                        GitOp::DeleteBranch { name, force: true },
                    ));
                }
                GitOp::RemoveWorktree {
                    path,
                    name,
                    branch,
                    force: false,
                    delete_branch,
                } if err.contains("modified or untracked") => {
                    self.notice = None;
                    self.modal = Some(Modal::confirm(
                        "Uncommitted changes",
                        format!(
                            "{name} has uncommitted or untracked changes.\n\
                             Remove it anyway and lose them for good (git worktree remove --force)?"
                        ),
                        GitOp::RemoveWorktree {
                            path,
                            name,
                            branch,
                            force: true,
                            delete_branch,
                        },
                    ));
                }
                GitOp::Ignore {
                    path,
                    target,
                    untrack: false,
                } if err.contains(IGNORE_TRACKED) => {
                    self.notice = None;
                    self.modal = Some(Modal::confirm(
                        "Stop tracking?",
                        format!(
                            "{path} is tracked, so ignoring it alone won't hide it.\n\
                             Add it to {} and stop tracking it (git rm --cached)? \
                             It stays on disk.",
                            target.label()
                        ),
                        GitOp::Ignore {
                            path,
                            target,
                            untrack: true,
                        },
                    ));
                }
                GitOp::Undo { .. } if kept => {
                    self.notice = None;
                    self.error = Some(err);
                }
                _ => {
                    self.notice = None;
                    self.error = Some(format!("{label} failed:\n{err}"));
                }
            },
        }
        self.update(Action::Refresh);
    }

    /// Points the details pane at whatever the focused pane has selected.
    fn refresh_details(&mut self, force: bool) {
        // Leaving details leaves what it would go back to.
        if self.focus != PaneId::Details {
            self.back.clear();
        }
        match self.focus {
            PaneId::Status => {
                if let Some(entry) = self.status.selected().cloned() {
                    self.show_file(entry, force);
                } else if let Some(folder) = self.status.selected_folder().map(str::to_string) {
                    let entries = self.status.entries_in(&folder);
                    self.show_folder(folder, entries, force);
                } else if force {
                    self.details.clear();
                }
            }
            PaneId::Graph | PaneId::Branches => {
                let stash = (self.focus == PaneId::Branches)
                    .then(|| self.branches.selected_stash().cloned())
                    .flatten();
                if let Some(stash) = stash {
                    self.show_stash(stash);
                } else if let Some(oid) = self.graph.selected().map(|c| c.oid.to_string()) {
                    self.show_commit(oid);
                }
            }
            PaneId::Details => {}
        }
    }

    fn show_file(&mut self, entry: StatusEntry, force: bool) {
        let subject = DetailsSubject::File(entry.path.clone());
        if !force && self.details.subject() == Some(&subject) {
            return;
        }
        self.details.request(subject, format!("Diff {}", entry.path));
        self.want_details(DetailsLoad::File(entry), force);
    }

    fn show_folder(&mut self, folder: String, entries: Vec<StatusEntry>, force: bool) {
        let subject = DetailsSubject::Folder(folder.clone());
        if !force && self.details.subject() == Some(&subject) {
            return;
        }
        self.details.request(subject, format!("Diff {folder}"));
        self.want_details(DetailsLoad::Folder { folder, entries }, force);
    }

    fn show_stash(&mut self, stash: Stash) {
        let subject = DetailsSubject::Stash(stash.oid.clone());
        if self.details.subject() == Some(&subject) {
            return;
        }
        self.details.request(subject, stash.name());
        self.want_details(DetailsLoad::Stash(stash), false);
    }

    /// Opens the selected stash fullscreen.
    fn expand_stash(&mut self) {
        let Some(stash) = self.branches.selected_stash().cloned() else {
            return;
        };
        self.show_stash(stash);
        self.details_open = true;
        self.set_zoom(Zoom::Full(PaneId::Details));
        self.focus = PaneId::Details;
    }

    /// Opens the selected file fullscreen to stage it by hunk or line.
    fn open_staging(&mut self) {
        let Some(entry) = self.status.selected().cloned() else {
            return;
        };
        self.details.request_stage(entry.clone());
        self.want_details(DetailsLoad::Stage(entry), true);
        self.details_open = true;
        if self.zoom != Zoom::Full(PaneId::Details) {
            self.zoom_before_staging = self.zoom;
        }
        self.set_zoom(Zoom::Full(PaneId::Details));
        self.focus = PaneId::Details;
    }

    /// The status pane's selected file in the editor, at its first change
    /// once that's loaded.
    fn edit_status_file(&mut self) {
        let Some(entry) = self.status.selected().cloned() else {
            self.notice = Some("no file to open here".into());
            return;
        };
        let repo = self.repo.clone();
        self.ctx.spawn(move || loaders::status_edit_target(repo, entry));
    }

    /// Opens `target` in the editor: the working-tree file, or if it isn't
    /// there, a read-only copy from the target's commit.
    fn open_in_editor(&mut self, target: EditTarget) {
        let file = editor::abs_path(self.repo.root(), &target.path);
        if file.exists() {
            self.start_editor(&file, target.line);
        } else if target.rev.is_some() {
            let repo = self.repo.clone();
            let dir = std::env::temp_dir().join("tt-git").join(self.repo.name());
            self.ctx.spawn(move || loaders::edit_snapshot(repo, dir, target));
        } else {
            self.notice = Some(format!("{} isn't in the working tree", target.path));
        }
    }

    /// Previews the details pane's file, or its version before the commit
    /// when `old`, with Quick Look: a working-tree file as it is, anything
    /// else from a copy a job writes.
    fn quick_look(&mut self, old: bool) {
        let target = match self.details.quick_look_target(old) {
            Ok(target) => target,
            Err(why) => {
                self.notice = Some(why);
                return;
            }
        };
        if target.rev.is_some() {
            let repo = self.repo.clone();
            self.ctx
                .spawn(move || loaders::quick_look_copy(repo, crate::quick_look::dir(), target));
            return;
        }
        let file = editor::abs_path(self.repo.root(), &target.path);
        if file.exists() {
            self.quick_look = Some(file);
        } else {
            self.notice = Some(format!("{} isn't in the working tree", target.path));
        }
    }

    /// Works out the editor command for `file` and leaves it for the
    /// runner to start.
    fn start_editor(&mut self, file: &std::path::Path, line: Option<u32>) {
        let repo = &self.repo;
        let cfg = &self.config.editor;
        let (command, from) = editor::choose(cfg, |k| std::env::var(k).ok(), || repo.core_editor());
        match editor::launch(cfg, &command, from, repo.root(), file, line) {
            Ok(launch) => self.editor = Some(launch),
            Err(e) => self.error = Some(e),
        }
    }

    /// Leaves the staging view for the status pane.
    fn close_staging(&mut self) {
        self.details.clear();
        self.details_open = false;
        if self.zoom == Zoom::Full(PaneId::Details) {
            // Back to the status column if staging was opened from it.
            let zoom = match std::mem::take(&mut self.zoom_before_staging) {
                Zoom::Status => Zoom::Status,
                _ => Zoom::Off,
            };
            self.set_zoom(zoom);
        }
        self.focus = PaneId::Status;
        self.refresh_details(true);
    }

    /// Reloads the staging view after the status changed, or goes back to
    /// the status pane once its file has no changes left.
    fn refresh_staging(&mut self) {
        let Some(path) = self.details.stage().map(|v| v.path().to_string()) else {
            return;
        };
        match self.status.all_entries().iter().find(|e| e.path == path).cloned() {
            Some(entry) => self.want_details(DetailsLoad::Stage(entry), true),
            None => self.close_staging(),
        }
    }

    /// Shows `oid` in details, staying in the files view if that's open.
    fn show_commit(&mut self, oid: String) {
        if matches!(self.details.subject(), Some(DetailsSubject::CommitFiles(_))) {
            self.show_commit_files(oid);
        } else {
            self.show_commit_plain(oid);
        }
    }

    fn show_commit_plain(&mut self, oid: String) {
        let subject = DetailsSubject::Commit(oid.clone());
        if self.details.subject() == Some(&subject) {
            return;
        }
        let short = oid.chars().take(7).collect::<String>();
        self.details.request(subject, format!("Commit {short}"));
        self.want_details(DetailsLoad::Commit(oid), false);
    }

    fn show_commit_files(&mut self, oid: String) {
        let subject = DetailsSubject::CommitFiles(oid.clone());
        if self.details.subject() == Some(&subject) {
            return;
        }
        let short = oid.chars().take(7).collect::<String>();
        self.details.request(subject, format!("Commit {short} files"));
        self.want_details(DetailsLoad::CommitFiles(oid), false);
    }

    /// Notes the load the details subject now needs. It starts at the end
    /// of the current input or action, once details is on screen.
    fn want_details(&mut self, load: DetailsLoad, force: bool) {
        let force = force || matches!(&self.details_wanted, Some((w, true)) if w.subject() == load.subject());
        self.details_wanted = Some((load, force));
    }

    /// Whether the details pane is drawn (a split plugin pane takes its place).
    fn details_visible(&self) -> bool {
        self.shows(PaneId::Details) && !self.has_split_pane()
    }

    /// Starts the wanted details load if details is on screen.
    fn flush_details(&mut self) {
        if self.details_wanted.is_none() || !self.details_visible() {
            return;
        }
        if let Some((load, force)) = self.details_wanted.take() {
            self.start_details(load, force);
        }
    }

    /// Starts `load` if it's still for the subject and details is on screen,
    /// one at a time per kind; otherwise keeps it until details shows.
    fn start_details(&mut self, load: DetailsLoad, force: bool) {
        if self.details.subject() != Some(&load.subject()) {
            return;
        }
        if !self.details_visible() {
            if self.details_wanted.is_none() {
                self.details_wanted = Some((load, true));
            }
            return;
        }
        let kind = load.kind();
        let Some(load) = self.details_jobs[kind].request(load, force) else {
            return;
        };
        let repo = self.repo.clone();
        let job = load.clone();
        let highlight = self.config.syntax;
        let done = self.ctx.spawn_watched(move || match job {
            DetailsLoad::Commit(oid) => loaders::load_commit_details(repo, oid, highlight),
            DetailsLoad::CommitFiles(oid) => loaders::load_commit_files(repo, oid),
            DetailsLoad::File(entry) => loaders::load_file_diff(repo, entry, highlight),
            DetailsLoad::Stage(entry) => loaders::load_stage_diffs(repo, entry, highlight),
            DetailsLoad::Stash(stash) => loaders::load_stash_details(repo, stash, highlight),
            DetailsLoad::Folder { folder, entries } => loaders::load_folder_diff(repo, folder, entries, highlight),
        });
        self.details_jobs[kind].started(load, done);
    }

    /// The running details load of `kind` reported back, if `is_it` says
    /// so; starts the one waiting on it.
    fn details_finished(&mut self, kind: usize, is_it: impl FnOnce(&DetailsLoad) -> bool) {
        if let Some(next) = self.details_jobs[kind].finished(is_it) {
            self.start_details(next, false);
        }
    }

    /// Loads a files-view diff, unless the view has moved on from it.
    fn spawn_file_diff(&mut self, item: (String, CommitFile)) {
        let (oid, file) = item.clone();
        let wanted = self.details.subject() == Some(&DetailsSubject::CommitFiles(oid.clone()))
            && self.details.selected_file().is_some_and(|f| f.path == file.path);
        if !wanted {
            return;
        }
        let repo = self.repo.clone();
        let highlight = self.config.syntax;
        let done = self
            .ctx
            .spawn_watched(move || loaders::load_commit_file_diff(repo, oid, file, highlight));
        self.file_diff_job.started(item, done);
    }

    /// Puts what details shows aside for `esc` to come back to.
    fn push_back(&mut self) {
        let label = if self.focus == PaneId::Details {
            self.details.back_label()
        } else {
            // The pane's name: `Status`.
            format!("{:?}", self.focus)
        };
        let details = self.details.save();
        self.back.push(Back {
            details,
            label,
            focus: self.focus,
            zoom: self.zoom,
            details_open: self.details_open,
        });
    }

    /// Goes back to the view the one shown was opened from, as it was.
    fn go_back(&mut self) {
        let Some(back) = self.back.pop() else { return };
        let ctx = self.ctx.clone();
        self.details.restore(back.details, &ctx);
        if let Some(view) = self.details.blame_mut() {
            view.set_dates(self.graph.dates);
        }
        self.focus = back.focus;
        self.set_zoom(back.zoom);
        self.details_open = back.details_open;
        // A load that finished while put aside was dropped: ask again.
        if self.details.loading() {
            match self.details.subject().cloned() {
                Some(DetailsSubject::Commit(oid)) => self.want_details(DetailsLoad::Commit(oid), true),
                Some(DetailsSubject::CommitFiles(oid)) => self.want_details(DetailsLoad::CommitFiles(oid), true),
                _ if self.focus != PaneId::Details => self.refresh_details(true),
                _ => {}
            }
        }
    }

    /// Opens a blame of `path` as of `rev` (the working tree when `None`)
    /// fullscreen, on `line`. `esc` comes back to what was showing.
    fn open_blame(&mut self, path: String, rev: Option<String>, label: String, line: u32) {
        self.push_back();
        let view = BlameView::open(path, rev, label, line, self.graph.dates, self.clock.clone(), &self.ctx);
        self.details.open_blame(view);
        self.details.set_trail(self.back.last().map(|b| b.label.clone()));
        self.details_open = true;
        self.set_zoom(Zoom::Full(PaneId::Details));
        self.focus = PaneId::Details;
    }

    /// Blames the status pane's selected file in the working tree.
    fn blame_status_file(&mut self) {
        let Some(entry) = self.status.selected().cloned() else {
            self.notice = Some("no file to blame here".into());
            return;
        };
        if entry.is_untracked() || entry.index == FileState::Added {
            self.notice = Some(format!("{} isn't committed yet: nothing to blame", entry.path));
            return;
        }
        // A file deleted from the working tree is blamed as it was in HEAD.
        let (rev, label) = if entry.worktree == FileState::Deleted || entry.index == FileState::Deleted {
            (Some("HEAD".to_string()), "HEAD")
        } else {
            (None, "working tree")
        };
        self.open_blame(entry.path, rev, label.to_string(), 1);
    }

    /// Blames the file details shows, as of the commit it's from (the
    /// working tree for a working-tree diff), on the line at the top.
    fn blame_details_file(&mut self) {
        if self.details.stage().is_some() || self.details.blame().is_some() {
            return;
        }
        match self.details.edit_target() {
            Ok(target) => {
                let label = target
                    .rev
                    .as_deref()
                    .map_or_else(|| "working tree".to_string(), short_rev);
                self.open_blame(target.path, target.rev, label, target.line.unwrap_or(1));
            }
            Err(why) => self.notice = Some(why),
        }
    }

    /// Opens the commit behind blame's selected line, with that file
    /// selected and the line marked in its diff. `esc` comes back.
    fn open_blame_commit(&mut self) {
        let Some((commit, path, line)) = self.details.blame().and_then(BlameView::selected) else {
            return;
        };
        if commit.is_uncommitted() {
            self.notice = Some("this line isn't committed yet: there's no commit to open".into());
            return;
        }
        let (oid, path) = (commit.oid.clone(), path.to_string());
        self.push_back();
        self.show_commit_files(oid);
        self.details.focus_file(path, line);
        self.details.set_trail(self.back.last().map(|b| b.label.clone()));
    }

    /// How many lines the focused blame has; 0 when blame isn't focused
    /// or hasn't loaded.
    fn blame_line_count(&self) -> usize {
        match self.details.blame() {
            Some(view) if self.focus == PaneId::Details && self.details.stage().is_none() => view.line_count(),
            _ => 0,
        }
    }

    /// `t` in blame: the same date style as the graph's, switched for both.
    fn toggle_blame_dates(&mut self) {
        self.graph.dates = self.graph.dates.toggled();
        let dates = self.graph.dates;
        if let Some(view) = self.details.blame_mut() {
            view.set_dates(dates);
        }
    }

    /// Opens the selected commit fullscreen as changed files beside a diff.
    fn expand_details(&mut self) {
        let Some(oid) = self.graph.selected().map(|c| c.oid.to_string()) else {
            return;
        };
        self.show_commit_files(oid);
        self.details_open = true;
        self.set_zoom(Zoom::Full(PaneId::Details));
        self.focus = PaneId::Details;
    }

    /// Switches details between the plain commit and its changed files
    /// beside or below the selected file's diff.
    fn toggle_files(&mut self) {
        match self.details.subject().cloned() {
            Some(DetailsSubject::Commit(oid)) => self.show_commit_files(oid),
            Some(DetailsSubject::CommitFiles(oid)) => self.show_commit_plain(oid),
            _ => {}
        }
    }

    /// `[` `]` in details: shows the commit a row above or below the one
    /// shown in the graph, the stash in the Stash tab, or the file in the
    /// status pane (as a diff or in the staging view), moving that pane's
    /// selection with it.
    fn step_details(&mut self, cmd: Command) {
        let step = if matches!(cmd, Command::NewerCommit | Command::PrevFile) {
            Command::MoveUp
        } else {
            Command::MoveDown
        };
        let ctx = self.ctx.clone();
        match self.details.subject().cloned() {
            Some(DetailsSubject::Commit(oid) | DetailsSubject::CommitFiles(oid)) => {
                if self.graph.selected().is_none_or(|c| c.oid != oid) {
                    self.notice = Some("this commit isn't selected in the graph: nothing to step from".into());
                    return;
                }
                self.graph.on_command(step, &ctx);
                if let Some(next) = self.graph.selected().map(|c| c.oid.to_string()) {
                    self.show_commit(next);
                }
            }
            Some(DetailsSubject::Stash(oid)) => {
                if self.branches.selected_stash().is_none_or(|s| s.oid != oid) {
                    return;
                }
                self.branches.on_command(step, &ctx);
                if let Some(next) = self.branches.selected_stash().cloned() {
                    self.show_stash(next);
                }
            }
            Some(DetailsSubject::File(path) | DetailsSubject::Stage(path) | DetailsSubject::Folder(path)) => {
                let selected = self.status.selected().map(|e| e.path.as_str());
                if selected.or(self.status.selected_folder()) != Some(path.as_str()) {
                    return;
                }
                // Steps file to file, past the tree's folders.
                if !self.status.step_file(step == Command::MoveUp) {
                    return;
                }
                let Some(next) = self.status.selected().cloned() else {
                    return;
                };
                if self.details.stage().is_some() {
                    if next.path != path {
                        self.details.request_stage(next.clone());
                        self.want_details(DetailsLoad::Stage(next), true);
                    }
                } else {
                    self.show_file(next, false);
                }
            }
            _ => {}
        }
    }

    fn run_command(&mut self, cmd: Command) {
        let before = self.focus;
        self.dispatch(cmd);
        if self.focus != before {
            self.settle_focus(before);
            self.refresh_details(false);
        }
    }

    fn step_zoom(&mut self) {
        let zoom = match self.zoom {
            Zoom::Off if self.focus == PaneId::Status => Zoom::Status,
            Zoom::Off => {
                if self.focus != PaneId::Details {
                    self.focus = PaneId::Graph;
                }
                Zoom::Full(self.focus)
            }
            Zoom::Wide | Zoom::Status | Zoom::Full(_) => Zoom::Off,
        };
        self.set_zoom(zoom);
    }

    /// Makes the newly focused pane visible: unzoom, then open details (to
    /// focus it) or close it (to focus a pane it covers). Falls back to
    /// `before` if neither helps.
    fn settle_focus(&mut self, before: PaneId) {
        if self.shows(self.focus) {
            return;
        }
        // The status column has the whole layout beside it: opening or
        // closing details is enough, and keeps the column.
        if self.zoom == Zoom::Status {
            let open = self.details_open;
            self.details_open = self.focus == PaneId::Details;
            if self.shows(self.focus) {
                return;
            }
            self.details_open = open;
        }
        self.set_zoom(Zoom::Off);
        if self.shows(self.focus) {
            return;
        }
        self.details_open = self.focus == PaneId::Details;
        if !self.shows(self.focus) {
            self.focus = before;
        }
    }

    fn toggle_details(&mut self) {
        if self.shows(PaneId::Details) {
            self.close_details();
        } else {
            self.details_open = true;
            // A fullscreen graph has no room for details; drop back to wide.
            if self.zoom == Zoom::Full(PaneId::Graph) {
                self.set_zoom(Zoom::Wide);
            }
        }
    }

    fn close_details(&mut self) {
        // Leave the files view: next time details opens it's the plain commit.
        if let Some(DetailsSubject::CommitFiles(oid)) = self.details.subject().cloned() {
            self.show_commit_plain(oid);
        }
        self.details_open = false;
        if self.zoom == Zoom::Full(PaneId::Details) {
            self.set_zoom(Zoom::Off);
        }
        if self.focus == PaneId::Details {
            // A stash was opened from the branches pane; go back there.
            self.focus = if matches!(self.details.subject(), Some(DetailsSubject::Stash(_))) {
                PaneId::Branches
            } else {
                PaneId::Graph
            };
        }
    }

    fn dispatch(&mut self, cmd: Command) {
        match cmd {
            Command::Quit => self.should_quit = true,
            Command::Help => {
                self.show_help = !self.show_help;
                self.help_query.clear();
                self.help_tab = HelpTab::Keys;
            }
            Command::FocusNext => self.cycle_focus(1),
            Command::FocusPrev => self.cycle_focus(PaneId::ALL.len() - 1),
            Command::FocusLeft | Command::FocusDown | Command::FocusUp | Command::FocusRight => self.focus_toward(cmd),
            Command::FocusStatus => self.focus = PaneId::Status,
            Command::FocusBranches => self.focus = PaneId::Branches,
            Command::FocusGraph => self.focus = PaneId::Graph,
            Command::FocusDetails => self.focus = PaneId::Details,
            Command::Zoom => self.step_zoom(),
            Command::ToggleDetails if self.focus == PaneId::Graph => self.toggle_details(),
            Command::ExpandDetails if self.focus == PaneId::Graph => self.expand_details(),
            Command::ExpandDetails if self.focus == PaneId::Branches => self.expand_stash(),
            // esc in the graph ends a range selection first.
            Command::CloseDetails if self.focus == PaneId::Graph && self.graph.has_range() => self.graph.clear_range(),
            // With details already closed, esc in the graph drops its filter.
            Command::CloseDetails
                if self.focus == PaneId::Graph && !self.shows(PaneId::Details) && self.graph.is_filtered() =>
            {
                self.set_graph_filter(LogFilter::default())
            }
            // On a folder in the tree, enter folds it instead.
            Command::OpenStaging if self.focus == PaneId::Status && self.status.selected_folder().is_none() => {
                self.open_staging()
            }
            Command::ToggleTree if self.focus == PaneId::Status => self.toggle_status_tree(),
            Command::ToggleOrder if self.focus == PaneId::Graph => self.toggle_graph_order(),
            Command::ToggleBaseLane if self.focus == PaneId::Graph => self.toggle_base_lane(),
            // esc in a view opened on top of another goes back to it.
            Command::CloseDetails if self.focus == PaneId::Details && !self.back.is_empty() => self.go_back(),
            Command::Blame if self.focus == PaneId::Status => self.blame_status_file(),
            Command::Blame if self.focus == PaneId::Details => self.blame_details_file(),
            Command::OpenCommit if self.focus == PaneId::Details => self.open_blame_commit(),
            Command::ToggleDates if self.focus == PaneId::Details && self.details.blame().is_some() => {
                self.toggle_blame_dates()
            }
            Command::OpenInEditor if self.focus == PaneId::Status => self.edit_status_file(),
            Command::CloseDetails if self.focus == PaneId::Details && self.details.stage().is_some() => {
                self.close_staging()
            }
            // Commit straight from the staging view.
            Command::Commit if self.focus == PaneId::Details && self.details.stage().is_some() => {
                let ctx = self.ctx.clone();
                self.status.on_command(cmd, &ctx);
            }
            Command::CloseDetails if matches!(self.focus, PaneId::Graph | PaneId::Details) => self.close_details(),
            Command::Filter if self.focus == PaneId::Graph => self.open_graph_filter(),
            Command::FilterMessage if self.focus == PaneId::Graph => {
                self.modal = Some(Modal::prompt(
                    "Filter commits by message",
                    self.graph.filter.message.clone().unwrap_or_default(),
                    PromptAction::FilterMessage {
                        filter: self.graph.filter.clone(),
                        presets: self.message_presets(),
                    },
                ));
            }
            Command::FilterFolder if matches!(self.focus, PaneId::Graph | PaneId::Status) => {
                self.toggle_folder_filter()
            }
            // The graph has no tabs of its own; step the branches pane's.
            Command::NextTab | Command::PrevTab if self.focus == PaneId::Graph => {
                let ctx = self.ctx.clone();
                self.branches.on_command(cmd, &ctx);
            }
            // Pages the details beside the graph, leaving focus in the graph.
            Command::DetailsPageUp | Command::DetailsPageDown
                if self.focus == PaneId::Graph && self.shows(PaneId::Details) =>
            {
                let page = if cmd == Command::DetailsPageUp {
                    Command::PageUp
                } else {
                    Command::PageDown
                };
                let ctx = self.ctx.clone();
                self.details.on_command(page, &ctx);
            }
            Command::Refresh => self.update(Action::Refresh),
            Command::Palette => {
                // In blame, a number typed there goes to that line, as `:42` in vim.
                let lines = self.blame_line_count();
                self.modal = Some(Modal::palette(self.palette_items()).with_lines(lines));
            }
            Command::GoToLine => match self.blame_line_count() {
                0 => {}
                lines => self.modal = Some(Modal::go_to_line(lines)),
            },
            Command::PluginLogs => self.show_plugin_logs(),
            Command::Theme => self.open_theme_picker(),
            Command::About => self.modal = Some(Modal::About),
            Command::SelfUpdate if self.delegates_update => self.self_update_wanted = true,
            Command::SelfUpdate => self.check_update(),
            Command::OpenLink if self.focus == PaneId::Details => self.open_link(),
            Command::QuickLook | Command::QuickLookOld if self.focus == PaneId::Details && self.details.quick_look => {
                self.quick_look(cmd == Command::QuickLookOld)
            }
            Command::ToggleFiles if self.focus == PaneId::Details => self.toggle_files(),
            Command::NewerCommit | Command::OlderCommit | Command::PrevFile | Command::NextFile
                if self.focus == PaneId::Details =>
            {
                self.step_details(cmd)
            }
            Command::Continue | Command::Abort if self.focus != PaneId::Status => {
                let ctx = self.ctx.clone();
                self.status.on_command(cmd, &ctx);
            }
            Command::Push => self.update(Action::Run(GitOp::Push)),
            Command::Pull => self.update(Action::Run(GitOp::Pull)),
            Command::Undo => self.plan_undo(),
            Command::Agent => self.open_agent_dialog(),
            Command::OpenRepository if self.opens_repos => self.open_repo_wanted = true,
            Command::OpenRepository => {
                self.notice = Some("opening another repository needs the desktop app".into());
            }
            Command::ZoomIn | Command::ZoomOut | Command::ResetZoom if self.zooms => {
                self.zoom_wanted = Some(match cmd {
                    Command::ZoomIn => ZoomStep::In,
                    Command::ZoomOut => ZoomStep::Out,
                    _ => ZoomStep::Reset,
                });
            }
            Command::ZoomIn | Command::ZoomOut | Command::ResetZoom => {
                self.notice = Some("zooming needs the desktop app: use your terminal's font size".into());
            }
            Command::WindowStyle if self.styles => self.style_wanted = true,
            Command::WindowStyle => {
                self.notice = Some("the window style is the desktop app's: the terminal draws its own".into());
            }
            Command::Notifications if self.notifies => self.open_alerts_picker(),
            Command::TestNotification if self.notifies => self.want_test_notification(),
            Command::Notifications | Command::TestNotification => {
                self.notice = Some("notifications are the desktop app's: the terminal has none".into());
            }
            Command::Font if self.chooses_fonts => self.font_picker_wanted = true,
            Command::Font => {
                self.notice = Some("choosing a font needs the desktop app: use your terminal's font".into());
            }
            _ => {
                let ctx = self.ctx.clone();
                if self.focused_mut().on_command(cmd, &ctx) == EventState::NotConsumed {
                    tracing::debug!(?cmd, pane = ?self.focus, "command not handled");
                }
            }
        }
    }

    /// Moves focus to the nearest pane on screen in the direction of `cmd`
    /// (one of the `Focus{Left,Down,Up,Right}` commands), vim-window style.
    /// Panes that overlap the focused one across that direction win; ties go
    /// to the one whose middle is closest.
    fn focus_toward(&mut self, cmd: Command) {
        let Some(from) = self.pane_area(self.focus) else {
            return;
        };
        let sideways = matches!(cmd, Command::FocusLeft | Command::FocusRight);
        // A rect's extent across the direction of travel, as (start, end).
        let across = |r: Rect| if sideways { (r.y, r.bottom()) } else { (r.x, r.right()) };
        // Sorts best first: overlapping across, then nearest, then most centred.
        let score = |to: Rect| -> Option<(bool, u16, u32)> {
            let gap = match cmd {
                Command::FocusLeft => from.x.checked_sub(to.right())?,
                Command::FocusRight => to.x.checked_sub(from.right())?,
                Command::FocusUp => from.y.checked_sub(to.bottom())?,
                Command::FocusDown => to.y.checked_sub(from.bottom())?,
                _ => return None,
            };
            let ((a0, a1), (b0, b1)) = (across(from), across(to));
            let overlaps = a0 < b1 && b0 < a1;
            let off_centre = (u32::from(a0) + u32::from(a1)).abs_diff(u32::from(b0) + u32::from(b1));
            Some((!overlaps, gap, off_centre))
        };
        let next = self
            .pane_areas
            .iter()
            .filter(|(p, _)| *p != self.focus)
            .filter_map(|(p, r)| score(*r).map(|s| (s, *p)))
            .min_by_key(|(s, _)| *s);
        if let Some((_, pane)) = next {
            self.focus = pane;
        }
    }

    /// Moves focus `step` places round [`PaneId::ALL`], skipping hidden panes.
    fn cycle_focus(&mut self, step: usize) {
        let idx = PaneId::ALL.iter().position(|p| *p == self.focus).unwrap_or(0);
        let n = PaneId::ALL.len();
        if let Some(next) = (1..n)
            .map(|i| PaneId::ALL[(idx + i * step) % n])
            .find(|p| self.shows(*p))
        {
            self.focus = next;
        }
    }

    fn focused(&self) -> &dyn Component {
        match self.focus {
            PaneId::Status => &self.status,
            PaneId::Branches => &self.branches,
            PaneId::Graph => &self.graph,
            PaneId::Details => &self.details,
        }
    }

    fn focused_mut(&mut self) -> &mut dyn Component {
        match self.focus {
            PaneId::Status => &mut self.status,
            PaneId::Branches => &mut self.branches,
            PaneId::Graph => &mut self.graph,
            PaneId::Details => &mut self.details,
        }
    }
}

/// A revision as a title shows it: a commit id shortened, keeping a `^`.
/// Branch names one per line, indented, the first ten of them.
/// The hard reset confirm: what's thrown away for good, what `undo` (the
/// undo key, for the message) can bring back, and what's left alone.
fn hard_reset_message(plan: &ResetPlan, branch: &str, target: &str, undo: &str) -> String {
    let mut lines = vec![format!(
        "Reset {branch} to {target} and make the files match it (git reset --hard)?
"
    )];
    lines.push(match plan.changed {
        0 => "There are no uncommitted changes to lose.".to_string(),
        n => format!(
            "Uncommitted changes to {n} file{} are lost for good: {undo} can't bring them back.",
            if n == 1 { "" } else { "s" }
        ),
    });
    match plan.commits {
        0 => {}
        1 => lines.push(format!(
            "1 commit leaves {branch}. {} brings it back.",
            capitalize(undo)
        )),
        n => lines.push(format!(
            "{n} commits leave {branch}. {} brings them back.",
            capitalize(undo)
        )),
    }
    lines.push("Untracked files are left alone.".into());
    lines.join(
        "
",
    )
}

fn name_list(names: &[String]) -> String {
    const SHOWN: usize = 10;
    let mut lines: Vec<_> = names.iter().take(SHOWN).map(|n| format!("  {n}")).collect();
    if names.len() > SHOWN {
        lines.push(format!("  … and {} more", names.len() - SHOWN));
    }
    lines.join("\n")
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn short_rev(rev: &str) -> String {
    let (base, suffix) = rev.split_at(rev.find(['^', '~']).unwrap_or(rev.len()));
    let short = if base.len() >= 40 && base.bytes().all(|b| b.is_ascii_hexdigit()) {
        &base[..7]
    } else {
        base
    };
    format!("{short}{suffix}")
}
