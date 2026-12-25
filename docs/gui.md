# The desktop app: a maintainer's guide

tt-git's desktop app is `crates/tt-git-gui`, a separate `tt-git-gui` binary
drawn with [GPUI](https://gpui.rs/) and gpui-component. It runs the same
app as the TUI: `tt-git-app` holds the state and logic, and each front end
only draws it and feeds it input. This page is for whoever changes the
desktop app: where each part lives, how a pane is built, how to test it,
and how it's packaged.

For the big picture (the crates, what `tt-git-app` owns and what each
front end owns), see
[How it's built](https://thirtytech.github.io/tt-git/desktop/architecture/)
on the docs site.

Read [CLAUDE.md](../CLAUDE.md) first. Its build rules apply to everything
here: `CARGO_TARGET_DIR=target/agent` on every cargo command, your own
`TTGIT_CONFIG_DIR` and `TTGIT_STATE_DIR`, and a scratch repo.

## How the GUI works

| File | What it does |
|---|---|
| `src/main.rs` | Sets the app up as `tt-git`'s `main` does (config, themes, plugins) and opens the first window: the repository's, or the start window outside one. |
| `src/windows.rs` | Every way of opening a repository (command line, start window, "Open repository", another worktree) goes through `open_repo`/`open_path`: a new window with its own `AppModel`, or the window that shows it already brought forward. `pick_repos` is the native folder picker. The app quits when its last window closes. |
| `src/window_state.rs` | `<state_dir>/gui.json`: the last window's bounds and mode, and the recent repositories. `place` puts a new window on a display that still exists. Only `main` installs it, so tests never touch the state folder. |
| `src/handoff.rs` | One running copy. The first plain launch takes an exclusive lock on `<state_dir>/gui-handoff.lock` and listens on a local socket (`address`: `<state_dir>/gui-handoff.sock`, or a temp-dir one when that path is too long for a Unix socket; on Windows a named pipe named from a hash of the state folder). A later launch can't take the lock, so it connects: the running copy sends its pid (the new one calls `tt_git_win::foreground::allow` on it), the new one sends its `Request` (paths made absolute, its cwd, `--open-repository`, `--start-window`) as a JSON line and exits once it's acked. `serve` opens each request on GPUI's thread with `open`, as the launch would have. `start` keeps trying to claim or hand off for `WAIT` (2 s), then runs alone. `main` skips it for `--new-instance`, `--config`, `--no-plugins` and the filter flags. Only `main` calls `start`; tests call `open` and use temp state folders. |
| `src/start.rs` | The start window: recent repositories, "Open folder…", and a *Path:* line (`p`) to type a folder's path in (`~` expanded). `windows::pick_repos` errors that start `PICKER_ERROR` (`windows::is_picker_error`: the picker itself couldn't open, as on Linux without `xdg-desktop-portal`) open the start window on that line with `start::type_path`, from a repository window as well. |
| `src/update.rs`, `src/update/` | Updating the app: Check for Updates… (and the palette's Update tt-git, which `App::delegate_self_update` hands to the GUI), the daily check (`<state_dir>/gui-update.json`), and the restart. `install.rs` picks the release download for how this copy was installed and swaps it in; `instances.rs` is the registry of running copies (`<state_dir>/gui-instances`, a held file lock each) and the waiter (`tt-git-gui --finish-update`) that starts them again. The network and the swap go through the `Updater` trait, which only `main` installs; tests use a fake. |
| `src/git_path.rs` | On Windows, `main` calls `repair` before anything runs: when `git.exe` isn't on the process's `PATH` (it was started from an environment older than git's install), it adds the registry's `PATH` (machine, then user, `%VARS%` expanded) and Git for Windows' `InstallPath\cmd` to the end, through `tt_git_win::env::set_path`, and logs that it did. Elsewhere it does nothing. If git still can't run, `main` opens the start window with the error rather than exiting with it on a console a GUI app doesn't have. |
| `src/tt_git_bin.rs` | The `tt-git` plugins get as `TTGIT_BIN_PATH`. |
| `src/jump_list.rs` | The Windows taskbar's jump list (on macOS its entries make the Dock menu, `dock.rs`): the recent repositories from `window_state` (missing folders left out, titled by folder name, each running `tt-git-gui "<path>"`) and the Open repository… task (`--open-repository`). What goes in is worked out and unit-tested here on every OS; the Win32 calls are `tt_git_win::jump_list`. Rebuilt by `install` at startup and by `window_state::remember_repo`/`forget_repo`; an entry the user removes is forgotten. Only `main` installs it, so tests never touch the shell. |
| `src/dock.rs` | The macOS Dock icon. The badge: each window's `Taskbar` hands its `Badge` to `set_badge`, and `Badges` shows them together with `NSDockTile.setBadgeLabel` ("!" for conflicts or a stopped merge or rebase in any window, else the new commits added up; a closed window's part goes). The menu: `jump_list::refresh` calls `set_menu` with the recent repositories, given to GPUI's `set_dock_menu` as `OpenRecent` items and `PickRepositories`, handled in-process (`init`). Both are worked out and unit-tested here on every OS; the AppKit calls are safe `objc2` ones. Only `main` installs it, so tests never touch the Dock. |
| `src/services.rs` | Finder's "Open in tt-git" on folders (macOS). The bundle's `Info.plist` declares the service (`NSServices`, message `openFolder`, `public.folder`); macOS sends it to the running app, starting it if need be. `tt_git_win::services` is the services provider (Objective-C through `objc2`) and hands the folders over a channel to a GPUI task, which opens them with `windows::open_requested`: each in its window, then the start window closes, or shows why a folder isn't a repository. Only `main` installs it. |
| `src/app_id.rs` | The app's identity to the OS (`RELEASE_APP_ID`, `ThirtyTech.tt-git`, the AppUserModelID on Windows, which the installer's shortcuts carry too), set with GPUI's `set_app_identity` before the first window opens. `APP_ID` is what a build runs as: a debug build on Windows is `ThirtyTech.tt-git.dev`, so `cargo run` gets a taskbar button of its own and doesn't rewrite the installed app's toast registration and jump list. GPUI ignores it on Linux: there every window's `WindowOptions::app_id` is `APP_ID` too, the Wayland app id and X11 `WM_CLASS`, which must be the name of `packaging/linux/ThirtyTech.tt-git.desktop` (a test checks). The notification portal needs it to have a dot. On macOS `set_app_identity` does nothing: the identity is the bundle's `CFBundleIdentifier`, `net.thirtytech.tt-git` (`packaging/macos/Info.plist`). |
| `src/notify.rs` | `[ui] notifications`: `App::take_new_commits` comes out of `AppModel` as `AppEvent::NewCommits`, and the shell shows it with GPUI's `show_system_notification` while its window isn't focused (and `[ui.alerts] popup` is on; `badge` decides whether the taskbar counts it), tagged with the repository's root. The app decides which branches count (`new_commits.rs`: remote-tracking ones, local ones moved from outside the window, a busy local branch held a minute) and runs the Notifications picker (`app/alerts.rs`, offered after `App::enable_notifications`); a change there comes out as `App::take_alert_settings`, which `share_settings` puts in the `UiAlerts` global for every `Shell` to hand its own app (`set_alert_settings`). `init` handles clicks on them (bring the window forward; Pull sends `Command::Pull`). `Command::TestNotification` (the picker's last entry) comes out as `App::take_test_notification` and `AppEvent::TestNotification`; `test` shows `test_notification`, built from `notification` with sample commits, through the same `show`, focused or not, under a `test-notification:` tag whose Pull doesn't pull. GPUI's `TestAppContext` records the notifications, so its tests run headless. On Linux, `notify/portal.rs` sends them through the Notification portal instead (registered with the host portal registry as `APP_ID`) when the app is sandboxed or `ThirtyTech.tt-git.desktop` is installed; `main` starts it with `install_portal`, so tests never touch D-Bus. On Windows GPUI's toasts have no image and it registers their AppUserModelID with a `DisplayName` only, so `install_toasts` (from `main`) has `notify/icon.rs` write the app icon to `<state_dir>/notification-icon.png` and the 32px `assets/notification-badge.png` (made with ImageMagick: Windows shows a placeholder for the 256px icon and for one scaled by the `image` crate) to `notification-badge-<hash>.png`, named for its contents so Windows doesn't keep an old one, set the ID's `IconUri` to the badge with `windows-registry`, and has `notify/toast.rs` send the toasts itself through `tt_git_win::toast::Toaster`: the same text, buttons and tag, plus the full icon as an `appLogoOverride` image, with clicks sent back to `respond` over a channel. GPUI's path stays the fallback. The toast goes out from a task after the update that asked for it: making and showing one waits on another process, which pumps messages, and a repaint that came in during the update found the app borrowed and was dropped. On macOS GPUI posts through `UNUserNotificationCenter`, only from an app bundle (it leaves them off under `cargo run`); `ask_permission` asks macOS once per process when a window opens with the setting on, rather than with the first notification. |
| `src/taskbar.rs` | The Windows taskbar button, one `Taskbar` per window in the shell (on Linux it reports to `launcher_entry.rs`; on macOS its badge goes to `dock.rs`). `App::take_job_progress` (a network job running, or failed for two seconds) comes out of `AppModel` as `AppEvent::JobProgress` and shows as indeterminate or red progress. With `[ui] notifications` on, the badge: `App::take_repo_alert` (`AppEvent::RepoAlert`: conflicts, a stopped merge or rebase, each as `[ui.alerts]` lets through) and the new commits from `AppEvent::NewCommits` that came while the window wasn't focused, cleared when it's activated. Which badge shows and its picture (`dot`, BGRA pixels) are worked out and unit-tested here on every OS; the Win32 calls are `tt_git_win::taskbar`. The taskbar stacks the windows on one button, which shows the overlay set last and keeps a closed window's, so `overlays` keeps every window's badge and sends them all again, in `send_order` (the most pressing last), when one changes, a window is focused, or one closes (`forget`, from the shell's `on_release`). |
| `src/launcher_entry.rs` | The Linux dock's progress and badge. Each window's `Taskbar` hands it a `WindowEntry` (new commits, an alert that came while unfocused, a job running); the windows add up into one `Entry` for the app, sent as `com.canonical.Unity.LauncherEntry.Update` for `application://ThirtyTech.tt-git.desktop` with `zbus` from a thread of its own. Only `main` installs it, so tests never touch the session bus. |
| `src/model.rs` | `AppModel`, the GPUI entity that owns `tt_git_app::App`. A task applies the app's actions, a timer sends `Action::Tick` every 250 ms, and after every input it carries out what the app asks: `take_redraw` (notify), `take_clipboard` (system clipboard), `take_new_commits` (`AppEvent::NewCommits`, see `notify.rs`), `take_job_progress` and `take_repo_alert` (see `taskbar.rs`), `take_editor` (a windowed editor starts detached, a terminal one in a pane: see [Editors](#editors)), `should_quit` (close the window). |
| `src/shell.rs` | `Shell`, the window's view. Draws the layout, the help bar and what opens over the panes, sends every key to tt-git's keymap (except ctrl+c, cmd+c on macOS, while the error popup is open or the details pane has text selected: that's `Action::CopySelection`), and reports where each pane went (`begin_frame`, `set_layout`), as the TUI's `draw_app` does. |
| `src/keys.rs` | GPUI's `Keystroke` as tt-git's `KeyCombo`. tt-git's keymap resolves every key, text input included. There is no GPUI action per command. |
| `src/ime.rs` | Input methods. While `App::takes_text` (a prompt, the palette, a filter or search, a pane's search line), `Shell` is the window's `EntityInputHandler`, registered by a canvas in `ime::render`: a commit (`replace_text_in_range`) is typed into the app as one `KeyCombo::char` per character (`ime::keys_for`), and the marked text (`replace_and_mark_text_in_range`) is kept in `Ime` and drawn underlined in a box at the bottom left of the main area, measured as `COMPOSING`, whose bounds the IME's candidate window opens at (`bounds_for_range`). Outside text input `accepts_text_input` is false, so every key stays a key. On Windows a key the shell handles skips `TranslateMessage`, so only IME keys (VK_PROCESSKEY, VK_PACKET) reach the handler and nothing is typed twice. |
| `src/theme.rs` | `GuiTheme`: tt-git's colors as `Hsla`, every `StyleRole` as a `HighlightStyle`, the native style's `Surfaces` (ground, card, raised, hairlines, focus ring, scrim, mixed from the theme's background and text), and gpui-component's theme set to match. |
| `src/look.rs` | `UiLook`, the window style (`[ui] style`: `UiStyle::Native`, the default, or `Terminal`), a GPUI global like the zoom, switched by `Command::WindowStyle`. It sets the line height (`line_spacing`: 1.6 native, 1.4 terminal), names the OS's UI font (`ui_font_family`), and holds the native sizes, in rems. On Linux `with_fallbacks` gives each window's text `LINUX_FALLBACKS` (DejaVu Sans, Noto Sans and other common families) to take a missing glyph from; otherwise cosmic-text looks for Open Sans, which few desktops have, and warns "No default font match for SansSerif". |
| `src/font.rs` | `UiFont`, the app-wide font (`[ui] font` and `font_size`, changed by the font picker), a GPUI global; the installed fonts the picker lists; and `MonoFont`: the font and its cell size, at the zoom. A font that isn't installed falls back to the OS's usual one. |
| `src/zoom.rs` | `UiZoom`, the app-wide zoom (`[ui] zoom`), a GPUI global. The font scales with it, and so does gpui-component's `font_size`, which its `Root` makes each window's rem size. Size anything that isn't a number of cells in rems (or from `cx.theme().font_size`), not fixed pixels, so it zooms too. |
| `src/layout.rs` | The `[layout]` tree as resizable splits. Dragging a handle resizes them; each split keeps its sizes for the session, by its place and what it shows (`split_sizes` reads them). |
| `src/context_menu.rs` | The right-click menu every `PaneFrame` has: the focused pane's commands with their keys (`App::pane_commands`), each run as its key would. |
| `src/ui.rs` | `Ui`, what every view draws with, and `Measures`. |
| `src/frame.rs`, `src/rows.rs`, `src/text.rs`, `src/overlay.rs` | The building blocks (below). |
| `src/help_bar.rs` | The help bar. A plugin's failure in the notice (`App::notice_clickable`) is clicked as `Action::NoticeClicked`, which opens the plugin logs. |
| `src/menus.rs`, `src/menus/` | The menus (below), the title bar (`bar.rs`) and the app icon (`icon.rs`, `assets/`, `build.rs`). |
| `src/panes/`, `src/dialogs/`, `src/terminal.rs` | One file per area (below). |
| `src/testing.rs` | The GPUI test harness. |
| `src/gpui_tokio.rs` | Zed's tokio adapter, copied in. Jobs run on its runtime. |

Things that work differently from the TUI, on purpose:

- **Two styles.** The native style (the default) draws the panes as cards
  with headers in the OS's UI font, a status bar of key chips and dialogs
  with shadows; the terminal style draws as the TUI does. Only the chrome
  differs: the panes' text is the same monospace text, fitted in columns,
  in both. Draw through `PaneFrame`, `StyledRows` and the dialog helpers and
  you get both; check `ui.native()` only for chrome of your own, and take
  its colors from `GuiTheme` (`surfaces` for the native ones).

- **Sizes are in pixels, text in columns.** `geom::Rect` holds logical pixels
  in the GUI. View models still fit text to a width in columns, so the GUI
  draws everything in one monospace font and turns a measured size into
  columns and rows with `MonoFont::fit`. Places in `tt-git-app` that read a
  rect's size as terminal cells are marked `// GUI:` (see
  [Cell units](#cell-units)).
- **The app owns scrolling.** As in the TUI, a pane's `Cursor` keeps the
  scroll offset and the view model returns only the rows on screen. The
  GUI doesn't scroll lists itself: the wheel becomes `MouseKind::ScrollUp`
  and `ScrollDown` (one per 3 lines of movement) and the app scrolls.
- **One window per repository.** "Open repository" (in the palette and the
  Repository menu, from
  `Command::OpenRepository`, which only a front end that calls
  `App::enable_open_repository` offers) opens another in a window of its
  own. Opening another worktree still replaces the window, as the TUI
  does. Closing a window whose terminal editor is running asks first, and
  so does Quit in that window (both through `shell::may_close`). Restarting
  after an update quits every window (`menus::quit_all`), asking in a
  window with one running.
- **One process, many windows.** Nothing a window runs goes by the
  process's current folder, which windows share: git runs in the
  repository (`GitCli`), plugins in their own folder, editors and agents in
  the repository's root. Each window's app has its own API socket
  (`tt_git_plugin::socket::Server`), which stops listening when the window
  closes and drops the app.
- **Sizes come from the last frame.** GPUI lays out after it renders, so a
  view asks how many rows fit where its list was laid out last frame
  (`Ui::fit`). When that changes, the window draws again at once. Before
  the first frame the answer is 0.

## Where things live

Most work touches both `tt-git-app` and `tt-git-gui`. The rule: if the TUI
would do the same thing, it goes in `tt-git-app`; only drawing and the
window's own input go in `tt-git-gui`.

`tt-git-app` has:

- the state and its logic: `app.rs` and `app/`, `panes/`, `modal.rs`,
  `filter.rs`, `keymap.rs`, `pty_pane.rs` (plugin, agent and editor panes,
  and `encode_mouse` for programs that ask for the mouse);
- the view models, `view/<area>.rs`: what each pane and dialog shows, as
  rows of `TextSpan`s with a `StyleRole` each, fitted to a width in columns;
- what a click means: `mouse.rs` (`MouseTarget`, `PanePart`, `PaletteSpot`)
  and `App::mouse`, double clicks included;
- the shared types both front ends draw with: `view.rs`, `theme.rs`,
  `geom.rs`, `layout.rs`.

`tt-git-gui` has the windows and everything GPUI: the files in the table
above, and one file per area to draw.

| Area | `tt-git-app/src` | `tt-git-tui/src/draw` | `tt-git-gui/src` |
|---|---|---|---|
| Graph | `view/graph.rs`, `panes/graph.rs` | `graph.rs` | `panes/graph.rs` |
| Status | `view/status.rs`, `panes/status.rs` | `status.rs` | `panes/status.rs` |
| Branches | `view/branches.rs`, `panes/branches.rs` | `branches.rs` | `panes/branches.rs` |
| Details | `view/details.rs`, `panes/details.rs` | `details.rs` | `panes/details.rs`, `panes/details/diff.rs` |
| Staging | `view/stage.rs`, `panes/stage.rs` | `stage.rs` | `panes/details/stage.rs` |
| Blame | `view/blame.rs`, `panes/blame.rs` | `blame.rs` | `panes/details/blame.rs` |
| Dialogs | `view/dialogs.rs` and `view/dialogs/`, `modal.rs`, `filter.rs` | `modal.rs`, `filter.rs` | `dialogs/*.rs` |
| Terminal panes | `view/terminal.rs`, `pty_pane.rs` | `pty.rs` | `terminal.rs` |

The details pane draws staging, blame and the diff. `panes/mod.rs` picks
the file: staging goes to `details/stage.rs`, blame to `details/blame.rs`,
anything else to `details.rs`. Each draws the whole pane, its `PaneFrame`
included.

The pane structs' fields are `pub(crate)` unless a front end reads them.
Widen one only when a view model can't give the front end what it needs.

## The building blocks

All of them have rustdoc; `cargo doc -p tt-git-gui --open` with the agent
target dir.

- **`PaneCx`** (`panes/mod.rs`): what a pane's `render` gets. `app` is
  `&mut tt_git_app::App` (for `set_viewport`, `note_drawn`), `ui` is the
  `Ui`, `pane` and `focused` say which pane and whether it has the focus.
  Dialogs get `DialogCx` (`app`, `ui`).
- **`Ui`** (`ui.rs`): `theme` (`GuiTheme`), `font` (`MonoFont`), `style`
  (`UiStyle`; `ui.native()` says whether it's the native one),
  `fit(id)` (the columns and rows where the element measured as `id` was
  laid out), `measure(id)` (an element that records its parent's bounds as
  `id`; put it in a `.relative()` parent), and `send_mouse(MouseInput, cx)`.
  Clone it into event handlers.
- **`PaneFrame`** (`frame.rs`): the bordered pane with `[n] title` on top,
  in the focus colors when focused. In the native style it's a rounded card
  with a header in the UI font: the number on a chip, the pane's name (a
  `.title(text)` up to its first space or `:`), then the rest muted; focused,
  a border and ring in the focus color. `title_cols` counts from after the
  chip there. `.title(text)` or `.title_spans(spans)`
  (each span laid over the title look, like the branches tabs), then
  `.child(...)` for the body. It measures itself as `frame_id(pane)` (that's
  what the shell reports) and its body as `body_id(pane)`. A click or wheel
  that nothing inside handles goes to the app as on the border, which
  focuses the pane. More slots:
  - `.title_right(spans)`: spans pushed to the right end of the title line
    (blame's date and recency). The title is cut short before them.
    `title_cols(ui, pane)` is the columns the title line had after `[n] `
    last frame (it's measured as `title_id(pane)`), to fit both: the
    details pane picks its right part with `view::details::fit_title_right`.
  - `.on_title_click(|col| ...)`: what a click on column `col` of the title
    (after `[n] `) is for the app, or `None`. The column comes from where
    the text was laid out (GPUI's `TextLayout`), so it's exact whatever the
    font. The branches tabs use it.
  - `.bottom(left, right)`: a line along the bottom, under the body, for
    what the TUI writes on a pane's bottom border (the branches pane's
    conflicts and worktree sizes). Not drawn while both are empty.
  - `.tabs(tabs)`: `FrameTab`s for the native header's tab strip (the
    branches tabs), each clicked as its `target`. The terminal style
    ignores them; give it the tabs in the title as spans instead.
  - A right-click menu (`context_menu.rs`), on every pane.
- **`StyledRows`** (`rows.rs`): a list of one-line rows filling its parent.
  `StyledRows::new(ui, id, pane, rows)` measures itself as `id`, sends a
  click on line `n` as `MouseKind::Click` at body row `n` (a right click as
  `MouseKind::RightClick`, before the pane's menu opens), and the wheel as
  scroll steps. `.first_body_row(k)` when the pane draws `k` lines above the
  list; `.on_target(|line| ...)` for a list that is a part of its own
  (`PanePart::FileRow(line)` for the details file list). `.selectable()`
  lets the mouse select its text: a press and each move with the button
  down go to the app as `Action::SelectText` at the line and column under
  the pointer, the release as `Action::SelectEnd`. The app keeps the
  selection (`tt_git_app::panes::selection`, by line and column of the
  text, so it survives scrolling); the details text draws it over the rows
  with `GuiTheme::text_selection`. The error popup's message wraps, and in
  the native style isn't monospace, so `dialogs/error.rs` asks each line's
  `TextLayout` where the mouse is and sends `Action::SelectError`.
- **`StyledRow`** (`rows.rs`): one row. `StyledRow::new(theme, spans, row)`
  where `row` is the look of the whole row, laid under the spans as the TUI
  patches a line's style: `text::selection(picked, focused)` for a picked
  row, or a role such as `StyleRole::DiffAddLine`. The native style rounds
  a selection and insets the text (the list measures the inset width, so
  `fit` stays right). `StyledRow::with_pills` draws the graph's ref labels
  as pills, each in the columns its bracketed text had.
- **`StyledLine`** (`text.rs`): a line of spans as GPUI text, for anything
  that isn't a list row (titles, headers, a prompt's input).
- **`overlay::centered(content)`**: a layer over the main area with
  `content` in its middle, for dialogs. Dialogs use `prompt::layer(ui, …)`
  and `prompt::dialog_box`, which add the native style's scrim, corners and
  shadow; `help_bar::key_chip` draws a key as the native style does.
- **`GuiTheme`** (`theme.rs`): `role(role)` and `span(span)` give a
  `HighlightStyle`; `fg(role)` and `bg(role)` give colors; `background` and
  `foreground` are the window's.
- **`MonoFont`** (`font.rs`): `family`, `size`, `line_height`,
  `cell_width`, and `fit(size)`.

### Style roles

A view model never carries a style, only a `StyleRole` per span, and the
front end looks it up in the theme. There's a role for every `Theme` field:

`Plain`, `Muted`, `Error`, `Underlined`, `Border`, `BorderFocused`,
`Title`, `TitleFocused`, `Selected`, `SelectedUnfocused`, `HelpKey`,
`HelpKeyAccel` (the underlined letter of `[y]es`), `HelpText`, `Busy`,
`Lane(n)`, `LabelHead`, `LabelDetached`, `LabelLocal`, `LabelRemote`,
`LabelTag`, `Author`, `Date`, `Sha`, `DiffAdd`, `DiffDel`, `DiffHunk`,
`DiffHeader`, `DiffAddLine`, `DiffDelLine`, `Code(Class)`, `BlameHeat(n)`
(0 newest), `BlameAuthor(n)`, `BlameUncommitted`, `BlameLatest`,
`BlameOlder`, `SearchMatch`.

A span can lay a second role over its own: `TextSpan::with_over(role)`.
Code on a changed line and search matches use it. `view::code::code_spans`
turns code (syntax tokens and search matches) into spans the way the TUI's
`marked_code_spans` draws it; a test in `draw/spans.rs` checks the two look
the same.

If an area needs a look no role gives, add a role (and its `Theme` field)
rather than putting a style in a view model.

## Changing or adding a pane

`view/graph.rs`, `draw/graph.rs` and `panes/graph.rs` show the whole
pattern: read them first.

1. **The view model goes in `tt-git-app/src/view/<area>.rs`.** What a pane
   shows (which text, in which role, which row is picked, what's cut to
   fit) is a function on the pane state that returns plain data: rows of
   `TextSpan`s plus whatever the front end needs to lay them out (the
   visible range, a header, the selection). Keep ratatui, crossterm and
   GPUI out: `tt-git-app/tests/front_end_free.rs` fails if they get in. The
   pane's `set_viewport` stays the one place that scrolls.
2. **The TUI draws from it.** `draw/<area>.rs` calls the view model and only
   maps roles to styles (`theme.span(&span)`) and lays the result out. A
   change that isn't meant to alter the TUI must leave its insta snapshots
   alone. If one changes, the view model is wrong, not the snapshot.
3. **The view model's unit tests** sit next to it, as in `view/graph.rs`:
   the roles, the fitting to a width, the selection, the empty and loading
   states.
4. **The GUI view** is a file in `tt-git-gui`. The pattern:

   ```rust
   pub const ROWS: &str = "status";

   pub fn render(cx: &mut PaneCx) -> AnyElement {
       let (ui, focused) = (cx.ui, cx.focused);
       let pane = cx.app.status_mut();
       let fit = ui.fit(ROWS);
       pane.set_viewport(fit.rows);
       // `view` and `title` are what your view model provides.
       let view = pane.view(fit.rows, fit.cols);
       let rows = view
           .rows
           .iter()
           .map(|r| StyledRow::new(&ui.theme, &r.spans, selection(r.picked, focused)))
           .collect();
       PaneFrame::new(ui, PaneId::Status, focused)
           .title(pane.title())
           .child(StyledRows::new(ui, ROWS, PaneId::Status, rows))
           .into_any_element()
   }
   ```

   Clicks and the wheel go to the app as `MouseInput`, with the same
   `MouseTarget` the TUI's `input.rs` would make, so the app handles them
   the same way. Anything with a key in the TUI keeps working with no GUI
   code: the keymap handles it.
5. **GUI tests** go in a `#[cfg(test)] mod tests` at the bottom of the GUI
   file, with the harness in `testing.rs`:

   ```rust
   #[gpui::test]
   fn shows_the_changed_files(cx: &mut TestAppContext) {
       let sb = Sandbox::new();
       sb.commit_file("a.txt", "a", "first");
       sb.write("a.txt", "changed");
       let mut gui = Gui::open(cx, &sb);
       gui.press("tab");
       assert_eq!(gui.read(|app| app.focus()), PaneId::Status);
       let fit = gui.shell.read_with(&gui.cx, |shell, _| shell.ui().fit(ROWS));
       assert!(fit.rows > 0, "the list was drawn");
   }
   ```

   `Gui::open(cx, &sb)` opens the real window on a `Sandbox` repo and waits
   until the first loads are drawn. `press("ctrl+l")` sends a key in the
   keymap's syntax; `keystrokes("ctrl-l")` sends GPUI keystrokes through
   the window's real dispatch. Both wait until the app is idle (no jobs in
   flight, everything applied and drawn). `read(|app| ...)` reads the
   state; `gui.model.update(&mut gui.cx, ...)` gets `&mut App` to call a
   view model. `cx.simulate_click`, `cx.simulate_event` (wheel, mouse
   moves) and `cx.simulate_input` (text through the input handler, as an
   IME commits it) reach the window's real handlers; `ui.measure(id)` and
   `measures.this_frame(id)` say where an element was laid out, to aim
   them. GPUI tests check state, not pixels, and run headless on every OS.
   `Sandbox` comes from `tt-git-sandbox` (re-exported by `tt-git-testkit`,
   with `SandboxPlugins` for plugin folders).
6. **Look at it.** Run the binary on a scratch repo (below) and check the
   area against the TUI on the same repo.

## Commands

From the worktree root:

```sh
# One area's GUI tests, and all of them
CARGO_TARGET_DIR=target/agent cargo test -p tt-git-gui panes::status
CARGO_TARGET_DIR=target/agent cargo test -p tt-git-gui

# The view model's tests
CARGO_TARGET_DIR=target/agent cargo test -p tt-git-app view::status

# Everything (TUI snapshots, all tests, doc tests), lint and format
CARGO_TARGET_DIR=target/agent cargo insta test --workspace --check --unreferenced reject
CARGO_TARGET_DIR=target/agent cargo test --workspace --doc
CARGO_TARGET_DIR=target/agent cargo clippy --workspace --all-targets
cargo fmt --all
```

The first build of `tt-git-gui` takes several minutes: GPUI is large.

To run it, make a scratch repo in your scratchpad, then:

```sh
env -u TTGIT_SOCKET_PATH -u TTGIT_REPO_PATH \
  TTGIT_CONFIG_DIR=target/agent/dev/config TTGIT_STATE_DIR=target/agent/dev/state \
  CARGO_TARGET_DIR=target/agent cargo run -p tt-git-gui -- --no-plugins <scratch repo>
```

It logs to `target/agent/dev/state/logs/tt-git-gui.log` (`TTGIT_LOG=debug`
logs every key; `TTGIT_LOG=info,tt_git_gui=debug` logs the taskbar badge,
activation and toasts). A debug build also writes `borrow-trace.log` beside
it: a backtrace each time GPUI logs `RefCell already borrowed`, a window
event it dropped because something else held the app. The frames under
GPUI's callback name what that was (`borrow_trace.rs`).

On Windows, `badge_probe` checks the taskbar badge on a real desktop. It
runs the debug app on scratch repositories with notifications on, brings in
commits from outside, moves the focus and clicks the taskbar button, and
reads the badge from the app's log and from the button's pixels on screen.
It takes the mouse while it runs. Build the app first; options are in the
example's header.

```sh
CARGO_TARGET_DIR=target/agent cargo build -p tt-git-gui
CARGO_TARGET_DIR=target/agent cargo run -p tt-git-win --example badge_probe -- --rounds 6
CARGO_TARGET_DIR=target/agent cargo run -p tt-git-win --example badge_probe -- --scenario close-other --rounds 3
```

CI builds and tests `tt-git-gui` on Windows, macOS and Linux in its own
workflow, `.github/workflows/gui.yml`. The TUI's jobs in `ci.yml` leave it
out. On Linux GPUI needs system packages; `gui.yml` lists them.

## Screenshots for the docs

The docs site's `gui-*` images come from the real app: the `guishots`
example opens windows on the docs' mock repository
(`tt_git_testkit::mock`, the same one `docshots` draws for the terminal
app), presses keys, opens a title bar menu and a right-click menu, and
saves each window with GPUI's `Window::render_to_image` (a
`test-support` feature, which the example gets from the dev-dependencies).
From the checkout root:

```sh
env -u TTGIT_SOCKET_PATH -u TTGIT_REPO_PATH   TTGIT_CONFIG_DIR=target/agent/dev/config TTGIT_STATE_DIR=target/agent/dev/state   CARGO_TARGET_DIR=target/agent cargo run -p tt-git-gui --example guishots -- docs-site/screens/gui-captures
cd docs-site && pnpm screens:gui
```

The windows open on screen for a moment each and close again. Each PNG is
named after the system it was taken on (`overview-windows.png`), and
`pnpm screens:gui` saves it as `src/assets/screens/gui-overview-windows.webp`.
`render_to_image` exists on Windows and macOS only; on Linux, take the
window with the desktop's screenshot tool. On macOS the menu shot is
skipped, since the menus are in the system menu bar.

## Before you commit

- `cargo insta test --workspace --check --unreferenced reject` passes, with
  no TUI snapshot changes you didn't mean.
- View model changes have unit tests in `tt-git-app`, and GUI changes have
  `#[gpui::test]`s in their file.
- `cargo test --workspace --doc`, `cargo clippy --workspace --all-targets`
  and `cargo fmt --all` are clean.
- `tt-git-gui` builds, and you've run it and looked at what you changed.
- The docs site describes any change a user can see (see
  [AGENTS.md](../AGENTS.md)).

Commit as CLAUDE.md says: `refactor(<area>): ...` for a view model change
that leaves both front ends as they were, `feat(gui): ...` or
`fix(gui): ...` for the desktop app.

## Cell units

`geom::Rect` is in the front end's units: terminal cells in the TUI, logical
pixels in the GUI. The one place that needs cells is a PTY's size, and it
gets it from `view::terminal::pty_size(rect, cell_size)`, with the front
end's cell size from `App::set_cell_size` (1×1, the default, in the TUI).
`App::open_pane` and `App::open_agent_pane` both size their PTYs that way;
the GUI's terminal panes also resize the PTY to the rows and columns that
fit where they were laid out.

Still in cells: a plugin manifest's pane `width` and `height`
(`tt-git-plugin`'s `Dimension`) and `PtyPane::resize`, which takes rows
and columns.

Focus moves (`ctrl+h/j/k/l`) compare rects only with each other, and mouse
input arrives already hit-tested, so they work in either unit.

## Editors

`App::take_editor` hands the front end an `EditorLaunch`. The TUI suspends
itself and runs a terminal editor (`launch.terminal`) in its own terminal.
The GUI has no terminal to give, so `AppModel::after_input` calls
`App::open_editor_pane` (`app/editor_pane.rs`): the editor runs in a PTY
pane with the overlay placement, over the main area, titled with the
command and saying "quit <editor> to come back". Every key goes to it. The
release key (f12) doesn't leave it: the first press says the editor is
still running, a second in a row stops it ("stopped <editor>"). When the
editor exits the pane closes and the app applies
`EditorFinished(Ok(exit code))` itself, so what follows (the refresh, the
"editor exited with status N" notice) is the same as in the TUI. If it
can't start, the GUI sends `EditorFinished(Err)` and the error popup says
so. An editor with a window of its own starts detached and reports
`EditorFinished(Ok(None))` at once, as in the TUI.

The tests in `tt-git-gui/src/terminal/editor_tests.rs` use the test
binary itself as the terminal editor (the ignored test `fake_editor`), so
they run on every OS.

## Menus and the title bar

The menus list tt-git's commands; the keymap stays the only place keys
are bound. `menus::build(app)` makes them from the app as it is: tt-git
(About, Check for Updates…, Theme, Font, Native/terminal style, Notifications, Plugin logs, Quit), Repository, View, and a
menu named after the focused pane's key context with its `commands()`
(the help popup's first section). Each item shows the key
`display_key_text` gives in the focused context, so a rebind shows.
While a dialog, the help popup or an error is open, the command items are
disabled, since a key would go there too.

Every command item carries one action, `menus::RunCommand(Command)`. The
shell handles it by sending `Action::Command`, which is what a bound key
does. No GPUI key binding is made: the key is part of the item's text.
`About`, `CheckForUpdates` and `Quit` are the only other actions. `Quit`
sends the quit command to its own window (`Shell::quit`); when no shell
takes it (the start window is active, on macOS), `menus::init`'s handler
closes the active window. `About` sends `Command::About`, as *About* in
the palette does, which opens `Modal::About`. The GUI draws it in
`dialogs/about.rs`: the icon at 96px (`menus::icon::about_icon`), the
version, the developer, and links to the repository, gpui.rs and the
terminal app's install page that open with `cx.open_url`; the text it
shares with the TUI's is in `tt_git_app::view::dialogs::about`. Its keys go
to the app like any modal's (esc, enter, `q` or space close it; others
wait), and a click outside sends the app esc. The help popup's About tab
(`App::help_tab`, `HelpTab::About`) draws the same body,
`dialogs::about::content`, inside `dialogs/help.rs`.

Per platform (gpui-pre 0.3.9):

- **macOS**: `cx.set_menus` makes the native menu bar, installed by the
  active window when its menus change. The key follows the label,
  `Checkout  (o)`.
- **Windows and Linux**: GPUI keeps the menus but shows no menu bar, so
  the shell draws them in its title bar (`menus::bar`, gpui-component's
  `TitleBar` with a dropdown per menu). A picked item gives the focus back
  to the shell and dispatches the item's action to it. While a menu is
  open the shell ignores keys.

The window's title bar is always drawn by the app (`TitleBar` moves the
window and, under client-side decorations such as GNOME on Wayland, draws
its controls), with the app icon, the menus (not on macOS) and the title
in it. The title bar's icon is `menus::icon::title_icon`, the PNG scaled
down once to twice its 16px size (GPUI samples images without mipmaps; the
About dialog's `about_icon` is scaled the same way);
the start window's title bar draws it too. The window's icon: on X11 through
`WindowOptions::icon`, on Windows as the executable's icon resource
(`build.rs`); Wayland and macOS take it from the packages
(`packaging/`): on Wayland from `share/applications/ThirtyTech.tt-git.desktop`
and the hicolor icons in the Linux packages, tarball and AppImage (the file
name is the `app_id`, `ThirtyTech.tt-git`), on macOS from
`tt-git.app/Contents/Resources/tt-git.icns`.

## Packaging

The release's `gui` job (`.github/workflows/release.yml`) builds
`tt-git-gui` and `tt-git` and runs one script per OS from
`crates/tt-git-gui/packaging/`. Every download is named
`tt-git-gui-<tag>-<platform>.*`, apart from the TUI's archives, and carries
`tt-git` next to `tt-git-gui` (the Windows installer puts it in `bin`
beside it, the folder it adds to `PATH`).

| Script | Makes |
|---|---|
| `windows/package.ps1` | the zip, and the installer from `windows/tt-git.iss` (Inno Setup 6): per user or all users, Start menu entry, optional desktop shortcut, Explorer's "Open in tt-git" on folders (`Directory\shell` and `Directory\Background\shell`), `tt-git.exe` in `bin` with that folder on `PATH` (the `path` task, ticked; `[Code]` adds and removes the entry, in HKCU or HKLM), uninstall from Settings, a welcome page with the sidebar image (`windows/sidebar.svg`, rendered to `sidebar.bmp`). Never change its `AppId`. |
| `macos/package.sh` | `tt-git.app` (`Info.plist`, which also declares Finder's "Open in tt-git" service, and the `.icns` from `icons/`) in a `.dmg`, signed and notarized when the secrets are set. The `.dmg` comes from `macos/dmg.py` (dmgbuild, pinned in `dmg-requirements.txt`, installed into a venv, so the job needs `python3` and network access): the app and an Applications link at 128 points over `macos/dmg-background.svg`, rendered to `dmg-background.png` and `@2x.png`. The background is stored as an alias only; with dmgbuild's bookmark as well, macOS 26's Finder shows none. Finder draws the icon names in black on any picture background, so the background puts light tags under them. |
| `linux/package.sh` | the prefix tarball; the AppImage with `APPIMAGETOOL`; the `.deb`, `.rpm` and `.pkg.tar.zst` with `NFPM` (`linux/nfpm.yaml`, all under `/usr`) |

`install-gui.sh` at the repository root is published with each release and
installs the Linux tarball into `~/.local` or `TTGIT_PREFIX`.

The packages' dependencies in `nfpm.yaml` come from the release binary:
it links libxcb, libxkbcommon and libxkbcommon-x11, and loads
`libvulkan.so.1`, `libEGL.so.1` and `libwayland-client.so.0` when it
starts. Check them again when GPUI changes (`ldd`, and
`grep -ao 'lib[a-z0-9_-]*\.so[.0-9]*'` on the binary for what it loads).
The scripts run on CI only; to try the Linux ones locally, build in an
`ubuntu:22.04` container and install the packages in `debian`, `fedora`,
`opensuse/tumbleweed` and `archlinux` containers.

## Gotchas

- A test helper that opens a `Gui` must hand the `Sandbox` back with it. If
  the `Sandbox` is dropped, its repo is deleted and later git jobs fail
  with "could not run git: No such file or directory".
- Don't make a call that waits on another process (a toast, other WinRT or
  cross-process COM) while the app is borrowed, as it is in an update or a
  subscription. Windows pumps messages while it waits, and a repaint that
  comes in is dropped with `RefCell already borrowed`. Make the call from
  a spawned task instead, as `notify/toast.rs` does.
- `Gui::press` and `keystrokes` wait until the app is idle after each key.
  To check what happens when keys arrive back to back, call
  `model.key(..)` in a loop instead (see the shell's tests).

## Known gaps

- On Wayland the compositor places windows (xdg-shell gives an app no way
  to set a toplevel's position), so only the size (and maximized or
  fullscreen) comes back, not the position.
- `TTGIT_BIN_PATH` is the `tt-git` next to `tt-git-gui`, in `bin` beside
  it, or on `PATH`; with none, plugins get none.
- Wayland and macOS show no app icon when run from a cargo build: the
  icon comes with the packages (`ThirtyTech.tt-git.desktop` and the hicolor icons,
  `tt-git.app`'s `tt-git.icns`).
- Split sizes last for the session only; nothing saves them yet.
- One window state (`gui.json`'s `window`) for every repository.

## The mouse

The app does what the mouse means, for both front ends; a front end only
says what the pointer was over (`MouseTarget`, with a `PanePart` for parts
of a pane with clicks of their own: a branches tab, a details file row, the
diff, a staging row).

- **Double click**: the app spots two clicks on the same row and runs the
  pane's `Component::double_click` command, what `enter` does on it.
- **Right click**: the GUI sends `MouseKind::RightClick` (the TUI leaves the
  right button to the terminal), which focuses the pane and picks the row as
  a click does, never half of a double click. Then gpui-component's context
  menu opens with `App::pane_commands`. A list that takes the right click
  calls `window.prevent_default()` rather than stopping the event, so the
  frame doesn't send it again and the menu still opens. While the menu has
  the focus, the shell sends the app no keys.
- **The palette**: each entry is clicked as `MouseTarget::Palette(PaletteSpot::Row(n))`,
  the box as `Nothing`, the layer around it as `Outside`. The app runs the
  entry (`palette_pick_row`, then enter), closes on a click outside (esc),
  and moves the highlight with the wheel (up and down), as the keys would.
- **Plugin, agent and editor panes**: while the program in a pane has
  turned mouse reports on (`PtyPane::wants_mouse`, from vt100's
  `MouseProtocolMode`), `terminal::mouse_area` sends presses, releases,
  drags and the wheel to `App::pty_mouse` at the cell under the pointer
  (`cell_at`), which writes them to the PTY in the encoding the program
  asked for (`encode_mouse`: SGR, UTF-8 or the default X10 bytes). It only
  goes to the topmost pane, with no dialog, error or help open, and a press
  focuses the pane. Without mouse reports the pane gets no mouse at all.
