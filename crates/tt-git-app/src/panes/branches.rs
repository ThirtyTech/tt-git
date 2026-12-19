use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tt_git_core::branches::{matches_filter, tags_newest_first};
use tt_git_core::time::SharedClock;

use tt_git_core::{BaseBranches, BranchEntry, GitRef, RefKind, Stash, Worktree};
use unicode_width::UnicodeWidthStr;

use super::{BranchFocus, DrawnDates};
use crate::action::Action;
use crate::component::{Component, EventState};
use crate::jobs::Ctx;
use crate::keymap::{Command, Context, KeyCode, KeyCombo, KeyModifiers};
use crate::modal::{GitOp, Modal, PaletteItem, PaletteTarget, PromptAction, delete_word};
use crate::mouse::PanePart;
use crate::widgets::Cursor;

pub const STATE_WIDTH: usize = 9;
pub const DATE_WIDTH: usize = 4;
pub const AUTHOR_WIDTH: usize = 14;
/// Narrowest commit subject column worth showing in tag and merged/unmerged rows.
pub const SUBJECT_MIN_WIDTH: usize = 12;
/// Widest a plugin's decoration column gets.
pub const DECORATION_WIDTH: usize = 10;

/// The pane's lists, switched lazygit-style with `[` and `]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BranchTab {
    /// Every local and remote branch, by recent activity.
    #[default]
    All,
    /// Tags, newest first.
    Tags,
    /// Branches on the base's remote that aren't merged into it.
    Unmerged,
    /// Branches on the base's remote that are merged into it.
    Merged,
    /// Stashes, newest first.
    Stash,
    /// Every working tree of the repository, the main one first.
    Worktrees,
}

impl BranchTab {
    pub const ALL: [BranchTab; 6] = [
        BranchTab::All,
        BranchTab::Tags,
        BranchTab::Unmerged,
        BranchTab::Merged,
        BranchTab::Stash,
        BranchTab::Worktrees,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BranchTab::All => "Branches",
            BranchTab::Tags => "Tags",
            BranchTab::Stash => "Stash",
            BranchTab::Unmerged => "Unmerged",
            BranchTab::Merged => "Merged",
            BranchTab::Worktrees => "Worktrees",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// The tabs that compare branches with the base branch.
    pub fn compares(self) -> bool {
        matches!(self, BranchTab::Unmerged | BranchTab::Merged)
    }
}

/// Unified local + remote branch list sorted by recent activity, the tags,
/// and the branches merged and not merged into the base branch.
#[derive(Debug)]
pub struct BranchesPane {
    pub clock: SharedClock,
    entries: Vec<BranchEntry>,
    pub(crate) base: Option<BaseBranches>,
    /// Newest first.
    pub(crate) tags: Vec<GitRef>,
    /// Newest first.
    pub(crate) stashes: Vec<Stash>,
    /// The main worktree first.
    pub(crate) worktrees: Vec<Worktree>,
    /// How each worktree is shown and filtered: its path from the current
    /// directory.
    pub(crate) worktree_names: Vec<String>,
    /// Files with changes in each worktree, by path, once counted (`Err`
    /// when git couldn't tell).
    worktree_changes: HashMap<PathBuf, Result<usize, String>>,
    /// Commits each worktree's HEAD has that the base doesn't, by path,
    /// once counted.
    worktree_ahead: HashMap<PathBuf, u32>,
    /// Bytes each worktree's folder takes, by path, once measured (`Err`
    /// when it couldn't be read).
    worktree_sizes: HashMap<PathBuf, Result<u64, String>>,
    pub(crate) tab: BranchTab,
    /// Indices into the current tab's list that pass the filter.
    pub visible: Vec<usize>,
    pub(crate) filter: String,
    pub(crate) editing_filter: bool,
    /// One per tab, so switching back returns to the same row.
    cursors: [Cursor; BranchTab::ALL.len()],
    dates: DrawnDates,
    /// Short text plugins put next to branches: by plugin id, then by
    /// branch name. Each plugin gets a column in the full list.
    pub(crate) decorations: BTreeMap<String, HashMap<String, String>>,
    /// The base branch's commit that `conflicts` were checked against.
    merge_base: Option<String>,
    /// The files merging each tip (by commit) into the base would leave in
    /// conflict, once checked: none when it merges cleanly.
    conflicts: HashMap<String, Vec<String>>,
    /// Tips git couldn't check, not tried again until the base moves.
    merge_failed: HashSet<String>,
    /// git is too old to check merges.
    merge_unsupported: bool,
}

impl BranchesPane {
    /// The front end shows `rows` lines of the tab's list: keeps the
    /// selection among them, and pages by them. Call before drawing.
    pub fn set_viewport(&mut self, rows: usize) {
        self.cursor_mut().scroll_into_view(rows);
    }

    /// The front end drew the list's entries `range` (positions among
    /// those shown) at `now`: notes their dates, so a tick can tell when
    /// they'd read differently.
    pub fn note_drawn(&mut self, now: i64, range: std::ops::Range<usize>) {
        let list = self.list(self.tab);
        let mut dates = DrawnDates::new(now);
        for &i in &self.visible[range] {
            dates.add(match self.tab {
                BranchTab::Tags => self.tags[i].date,
                BranchTab::Stash => self.stashes[i].date,
                BranchTab::Worktrees => continue,
                _ => list[i].activity,
            });
        }
        self.dates = dates;
    }

    pub fn new(clock: SharedClock) -> Self {
        Self {
            clock,
            entries: Vec::new(),
            base: None,
            tags: Vec::new(),
            stashes: Vec::new(),
            worktrees: Vec::new(),
            worktree_names: Vec::new(),
            worktree_changes: HashMap::new(),
            worktree_ahead: HashMap::new(),
            worktree_sizes: HashMap::new(),
            tab: BranchTab::default(),
            visible: Vec::new(),
            filter: String::new(),
            editing_filter: false,
            cursors: [Cursor::default(); BranchTab::ALL.len()],
            dates: DrawnDates::default(),
            decorations: BTreeMap::new(),
            merge_base: None,
            conflicts: HashMap::new(),
            merge_failed: HashSet::new(),
            merge_unsupported: false,
        }
    }

    /// Replaces `plugin`'s decorations; an empty map removes its column.
    pub fn set_decorations(&mut self, plugin: &str, decorations: HashMap<String, String>) {
        if decorations.is_empty() {
            self.decorations.remove(plugin);
        } else {
            self.decorations.insert(plugin.to_string(), decorations);
        }
    }

    /// Drops the decorations of every plugin `keep` returns false for.
    pub fn retain_decorations(&mut self, keep: impl Fn(&str) -> bool) {
        self.decorations.retain(|plugin, _| keep(plugin));
    }

    /// Each plugin's decoration for `branch`.
    pub fn decorations_for(&self, branch: &str) -> BTreeMap<&str, &str> {
        self.decorations
            .iter()
            .filter_map(|(plugin, map)| Some((plugin.as_str(), map.get(branch)?.as_str())))
            .collect()
    }

    /// The decoration columns of the full list: each plugin with a value for
    /// a listed branch, and the widest of those values.
    pub fn decoration_columns(&self) -> Vec<(&str, usize)> {
        self.decorations
            .iter()
            .filter_map(|(plugin, map)| {
                let widest = self
                    .entries
                    .iter()
                    .filter_map(|e| map.get(&e.name))
                    .map(|text| text.width())
                    .max()?;
                Some((plugin.as_str(), widest.min(DECORATION_WIDTH)))
            })
            .filter(|(_, width)| *width > 0)
            .collect()
    }

    /// Whether a relative date drawn last frame would read differently at `now`.
    pub fn dates_stale(&self, now: i64) -> bool {
        self.dates.stale(now)
    }

    /// Replaces the lists, keeping the selection on the same row if it
    /// still exists. `refs` may hold any refs; only its tags are listed.
    pub fn set_entries(
        &mut self,
        entries: Vec<BranchEntry>,
        base: Option<BaseBranches>,
        refs: &[GitRef],
        stashes: Vec<Stash>,
        worktrees: Vec<Worktree>,
    ) {
        let keep = self.selected_name().map(str::to_string);
        let base_target = base.as_ref().map(|b| b.base_target.clone());
        if base_target != self.merge_base {
            self.conflicts.clear();
            self.merge_failed.clear();
            self.merge_base = base_target;
        }
        self.entries = entries;
        self.base = base;
        self.tags = tags_newest_first(refs);
        self.stashes = stashes;
        let base = names_base(&worktrees);
        self.worktree_names = worktrees
            .iter()
            .map(|w| tt_git_core::repo::relative_path(&w.path, &base))
            .collect();
        self.worktrees = worktrees;
        self.refilter();
        let pos = keep.and_then(|name| (0..self.visible.len()).position(|pos| self.name_at(pos) == name));
        if let Some(pos) = pos {
            self.cursor_mut().selected = pos;
        }
    }

    /// The unified list of every branch.
    pub fn entries(&self) -> &[BranchEntry] {
        &self.entries
    }

    pub fn base(&self) -> Option<&BaseBranches> {
        self.base.as_ref()
    }

    pub fn tab(&self) -> BranchTab {
        self.tab
    }

    /// The current tab's branches passing the filter, in display order
    /// (none on the tags tab).
    pub fn visible(&self) -> impl Iterator<Item = &BranchEntry> {
        let list = self.list(self.tab);
        self.visible.iter().filter_map(move |&i| list.get(i))
    }

    pub fn selected(&self) -> Option<&BranchEntry> {
        self.visible
            .get(self.cursor().selected)
            .and_then(|&i| self.list(self.tab).get(i))
    }

    /// The tags passing the filter, in display order, on the tags tab.
    pub fn visible_tags(&self) -> impl Iterator<Item = &GitRef> {
        let tags = self.tag_list();
        self.visible.iter().filter_map(move |&i| tags.get(i))
    }

    pub fn selected_tag(&self) -> Option<&GitRef> {
        self.visible
            .get(self.cursor().selected)
            .and_then(|&i| self.tag_list().get(i))
    }

    /// The stashes passing the filter, in display order, on the stash tab.
    pub fn visible_stashes(&self) -> impl Iterator<Item = &Stash> {
        let stashes = self.stash_list();
        self.visible.iter().filter_map(move |&i| stashes.get(i))
    }

    pub fn selected_stash(&self) -> Option<&Stash> {
        self.visible
            .get(self.cursor().selected)
            .and_then(|&i| self.stash_list().get(i))
    }

    /// Every worktree, the main one first.
    pub fn worktrees(&self) -> &[Worktree] {
        &self.worktrees
    }

    /// The worktree other than this one that has `branch` checked out,
    /// with its name as the worktrees tab shows it.
    pub fn worktree_with_branch(&self, branch: &str) -> Option<(&Worktree, &str)> {
        let i = self
            .worktrees
            .iter()
            .position(|w| !w.current && w.branch.as_deref() == Some(branch))?;
        Some((&self.worktrees[i], &self.worktree_names[i]))
    }

    /// The worktrees passing the filter, in display order, on the worktrees tab.
    pub fn visible_worktrees(&self) -> impl Iterator<Item = &Worktree> {
        let worktrees = self.worktree_list();
        self.visible.iter().filter_map(move |&i| worktrees.get(i))
    }

    pub fn selected_worktree(&self) -> Option<&Worktree> {
        self.visible
            .get(self.cursor().selected)
            .and_then(|&i| self.worktree_list().get(i))
    }

    /// The worktrees whose changes can be counted: those with a folder.
    pub fn countable_worktrees(&self) -> Vec<PathBuf> {
        self.worktrees
            .iter()
            .filter(|w| !w.bare && w.prunable.is_none())
            .map(|w| w.path.clone())
            .collect()
    }

    /// [`countable_worktrees`](Self::countable_worktrees) with the commit
    /// each has checked out.
    pub fn countable_worktree_heads(&self) -> Vec<(PathBuf, Option<String>)> {
        self.worktrees
            .iter()
            .filter(|w| !w.bare && w.prunable.is_none())
            .map(|w| (w.path.clone(), w.head.clone()))
            .collect()
    }

    /// Takes counts of each worktree's changed files and of its commits the
    /// base doesn't have.
    pub fn set_worktree_changes(&mut self, counts: Vec<(PathBuf, Result<usize, String>, Option<u32>)>) {
        self.worktree_ahead = counts
            .iter()
            .filter_map(|(path, _, ahead)| Some((path.clone(), (*ahead)?)))
            .collect();
        self.worktree_changes = counts.into_iter().map(|(path, changes, _)| (path, changes)).collect();
    }

    /// The base's commit and up to `limit` tips not yet checked for
    /// conflicts with it: worktrees' first, then the unmerged branches',
    /// then the rest of the full list's, in list order.
    pub fn unchecked_merges(&self, limit: usize) -> Option<(String, Vec<String>)> {
        if self.merge_unsupported {
            return None;
        }
        let base = self.merge_base.clone()?;
        let worktrees = self
            .worktrees
            .iter()
            .filter(|w| !w.bare)
            .filter_map(|w| w.head.as_deref());
        let unmerged = self
            .base
            .iter()
            .flat_map(|b| &b.unmerged)
            .filter_map(|e| Some(BaseBranches::tip(e)?.target.as_str()));
        let all = self.entries.iter().filter_map(BranchEntry::target);
        let mut seen = HashSet::new();
        let tips: Vec<String> = worktrees
            .chain(unmerged)
            .chain(all)
            .filter(|tip| {
                *tip != base
                    && !self.conflicts.contains_key(*tip)
                    && !self.merge_failed.contains(*tip)
                    && seen.insert(*tip)
            })
            .take(limit)
            .map(str::to_string)
            .collect();
        (!tips.is_empty()).then_some((base, tips))
    }

    /// Takes what checking `tips` against the base's commit `base` found.
    pub fn set_merge_conflicts(
        &mut self,
        base: &str,
        tips: Vec<String>,
        result: Result<Option<HashMap<String, Vec<String>>>, String>,
    ) {
        if self.merge_base.as_deref() != Some(base) {
            return;
        }
        match result {
            Ok(Some(mut found)) => {
                for tip in tips {
                    match found.remove(&tip) {
                        Some(files) => {
                            self.conflicts.insert(tip, files);
                        }
                        None => {
                            self.merge_failed.insert(tip);
                        }
                    }
                }
            }
            Ok(None) => self.merge_unsupported = true,
            Err(_) => self.merge_failed.extend(tips),
        }
    }

    /// The files merging `tip` into the base would leave in conflict, if
    /// it's been checked and there are any.
    fn conflicts_of(&self, tip: Option<&str>) -> Option<&[String]> {
        self.conflicts
            .get(tip?)
            .map(Vec::as_slice)
            .filter(|files| !files.is_empty())
    }

    /// `✗3` for a tip whose merge leaves 3 files in conflict.
    pub fn conflict_mark(&self, tip: Option<&str>) -> String {
        self.conflicts_of(tip)
            .map_or_else(String::new, |files| format!("✗{}", files.len()))
    }

    /// The commit a row of the current tab is checked by: a branch's tip
    /// (the compared one on the unmerged tab) or a worktree's HEAD.
    fn row_tip(&self, i: usize) -> Option<&str> {
        match self.tab {
            BranchTab::All => self.entries.get(i)?.target(),
            BranchTab::Unmerged => Some(BaseBranches::tip(self.list(self.tab).get(i)?)?.target.as_str()),
            BranchTab::Worktrees => self.worktrees.get(i)?.head.as_deref(),
            _ => None,
        }
    }

    /// Width of the conflict column on the current tab: the widest mark in
    /// its list, 0 (no column) while nothing conflicts.
    pub fn conflict_width(&self) -> usize {
        if !matches!(self.tab, BranchTab::All | BranchTab::Unmerged) {
            return 0;
        }
        (0..self.len(self.tab))
            .map(|i| self.conflict_mark(self.row_tip(i)).width())
            .max()
            .unwrap_or(0)
    }

    /// For the bottom border: the files the selected row's merge into the
    /// base would leave in conflict, as `✗ 2 conflicts with main: a, b`.
    pub fn conflict_summary(&self) -> Option<String> {
        let i = *self.visible.get(self.cursor().selected)?;
        let files = self.conflicts_of(self.row_tip(i))?;
        let base = &self.base.as_ref()?.base;
        let noun = if files.len() == 1 { "conflict" } else { "conflicts" };
        Some(format!("✗ {} {noun} with {base}: {}", files.len(), files.join(", ")))
    }

    /// Takes the disk space the folder of the worktree at `path` takes.
    pub fn set_worktree_size(&mut self, path: PathBuf, size: Result<u64, String>) {
        self.worktree_sizes.insert(path, size);
    }

    /// What a worktree row says about its size: `…` until measured, nothing
    /// for one without a folder.
    pub fn worktree_size(&self, wt: &Worktree) -> String {
        if wt.bare || wt.prunable.is_some() {
            return String::new();
        }
        match self.worktree_sizes.get(&wt.path) {
            Some(Ok(bytes)) => human_size(*bytes),
            Some(Err(_)) => "?".into(),
            None => "…".into(),
        }
    }

    /// The disk space the worktrees take together, `…` until each one with
    /// a folder is measured. Nested ones aren't counted twice: the main
    /// worktree's size leaves them out.
    pub fn worktrees_total(&self) -> String {
        let mut total = 0;
        for path in self.countable_worktrees() {
            match self.worktree_sizes.get(&path) {
                Some(Ok(bytes)) => total += bytes,
                Some(Err(_)) => {}
                None => return "…".into(),
            }
        }
        human_size(total)
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn list(&self, tab: BranchTab) -> &[BranchEntry] {
        match (tab, &self.base) {
            (BranchTab::All, _) => &self.entries,
            (BranchTab::Unmerged, Some(base)) => &base.unmerged,
            (BranchTab::Merged, Some(base)) => &base.merged,
            (BranchTab::Tags | BranchTab::Stash | BranchTab::Worktrees, _) | (_, None) => &[],
        }
    }

    fn worktree_list(&self) -> &[Worktree] {
        if self.tab == BranchTab::Worktrees {
            &self.worktrees
        } else {
            &[]
        }
    }

    fn tag_list(&self) -> &[GitRef] {
        if self.tab == BranchTab::Tags { &self.tags } else { &[] }
    }

    fn stash_list(&self) -> &[Stash] {
        if self.tab == BranchTab::Stash {
            &self.stashes
        } else {
            &[]
        }
    }

    /// How many rows `tab` has before filtering.
    pub fn len(&self, tab: BranchTab) -> usize {
        match tab {
            BranchTab::Tags => self.tags.len(),
            BranchTab::Stash => self.stashes.len(),
            BranchTab::Worktrees => self.worktrees.len(),
            _ => self.list(tab).len(),
        }
    }

    /// Name of the current tab's row `i` (an index into its unfiltered list).
    fn row_name(&self, i: usize) -> &str {
        match self.tab {
            BranchTab::Tags => &self.tags[i].short_name,
            BranchTab::Stash => &self.stashes[i].message,
            BranchTab::Worktrees => &self.worktree_names[i],
            _ => &self.list(self.tab)[i].name,
        }
    }

    /// Name of the visible row at `pos`.
    fn name_at(&self, pos: usize) -> &str {
        self.row_name(self.visible[pos])
    }

    fn selected_name(&self) -> Option<&str> {
        (self.cursor().selected < self.visible.len()).then(|| self.name_at(self.cursor().selected))
    }

    pub fn cursor(&self) -> &Cursor {
        &self.cursors[self.tab.index()]
    }

    fn cursor_mut(&mut self) -> &mut Cursor {
        &mut self.cursors[self.tab.index()]
    }

    fn refilter(&mut self) {
        self.visible = (0..self.len(self.tab))
            .filter(|&i| matches_filter(self.row_name(i), &self.filter))
            .collect();
        let len = self.visible.len();
        self.cursor_mut().clamp(len);
    }

    /// Moves `step` tabs along, wrapping round and skipping hidden ones.
    fn switch_tab(&mut self, step: usize, ctx: &Ctx) {
        let n = BranchTab::ALL.len();
        let mut next = self.tab;
        loop {
            next = BranchTab::ALL[(next.index() + step) % n];
            if self.shows_tab(next) {
                break;
            }
        }
        self.select_tab(next, ctx);
    }

    fn select_tab(&mut self, tab: BranchTab, ctx: &Ctx) {
        self.tab = tab;
        self.refilter();
        self.announce(ctx);
        if tab == BranchTab::Worktrees {
            ctx.emit(Action::CountWorktreeChanges);
        }
    }

    /// The Stash tab only shows while there are stashes, and the Worktrees
    /// tab while there's more than the main one (or while it's current).
    pub fn shows_tab(&self, tab: BranchTab) -> bool {
        match tab {
            _ if tab == self.tab => true,
            BranchTab::Stash => !self.stashes.is_empty(),
            BranchTab::Worktrees => self.worktrees.len() > 1,
            _ => true,
        }
    }

    /// On the merged and unmerged tabs, the selected branch for the graph
    /// to show on its own.
    pub fn focus(&self) -> Option<BranchFocus> {
        if !self.tab.compares() {
            return None;
        }
        let base = self.base.as_ref()?;
        let tip = BaseBranches::tip(self.selected()?)?;
        Some(BranchFocus {
            branch: tip.short_name.clone(),
            tip: tip.target.clone(),
            base: base.base.clone(),
            base_ref: base.base_ref.clone(),
        })
    }

    fn announce(&self, ctx: &Ctx) {
        ctx.emit(Action::BranchFocused(self.focus()));
        if let Some(stash) = self.selected_stash() {
            ctx.emit(Action::StashSelected(stash.clone()));
        }
        let oid = match self.tab {
            BranchTab::All => self.selected().and_then(BranchEntry::target),
            BranchTab::Tags => self.selected_tag().map(|t| t.target.as_str()),
            BranchTab::Worktrees => self.selected_worktree().and_then(|w| w.head.as_deref()),
            _ => None,
        };
        if let Some(oid) = oid {
            ctx.emit(Action::BranchSelected(oid.to_string()));
        }
    }

    /// The base branch picker: detect automatically, then every remote
    /// branch, then every local one.
    fn base_picker(&self) -> Modal {
        let current = self.base.as_ref().map(|b| b.base.as_str());
        let detected = self.base.as_ref().and_then(|b| b.detected.clone());
        let mut items = vec![PaletteItem {
            label: "Detect automatically".into(),
            hint: detected.unwrap_or_else(|| "none found".into()),
            target: PaletteTarget::Op(GitOp::SetBaseBranch(None)),
        }];
        let remotes = self.entries.iter().flat_map(|e| e.remotes.iter());
        let locals = self.entries.iter().filter_map(|e| e.local.as_ref());
        for r in remotes.chain(locals) {
            let hint = if Some(r.short_name.as_str()) == current {
                "current"
            } else {
                ""
            };
            items.push(PaletteItem {
                label: r.short_name.clone(),
                hint: hint.into(),
                target: PaletteTarget::Op(GitOp::SetBaseBranch(Some(r.short_name.clone()))),
            });
        }
        let selected = match &self.base {
            Some(b) if b.chosen => items.iter().position(|i| i.label == b.base).unwrap_or(0),
            _ => 0,
        };
        Modal::picker("Base branch", items, selected)
    }

    fn start_ref(entry: &BranchEntry) -> String {
        entry
            .local
            .as_ref()
            .or(entry.remotes.first())
            .map(|r| r.short_name.clone())
            .unwrap_or_else(|| entry.name.clone())
    }

    /// What resetting to `entry` resets to: the branch, or for the
    /// checked-out one its remote branch; `None` if it has none.
    fn reset_target(entry: &BranchEntry) -> Option<String> {
        if entry.is_head {
            entry.remotes.first().map(|r| r.short_name.clone())
        } else {
            Some(Self::start_ref(entry))
        }
    }

    /// What `d` on `entry` asks, or why it can't be deleted. A branch another
    /// worktree has checked out is deleted along with that worktree.
    fn delete_branch_modal(&self, entry: &BranchEntry) -> Result<Modal, String> {
        if let Some(local) = &entry.local
            && !entry.is_head
            && let Some((wt, name)) = self.worktree_with_branch(&local.short_name)
        {
            return delete_with_worktree_modal(&local.short_name, wt, name);
        }
        Self::delete_modal(entry).ok_or_else(|| "can't delete the checked-out branch".to_string())
    }

    fn delete_modal(entry: &BranchEntry) -> Option<Modal> {
        if let Some(local) = &entry.local {
            if entry.is_head {
                return None;
            }
            let unmerged_note = "\n(If it is not fully merged you will be asked to force-delete.)";
            return Some(Modal::confirm(
                "Delete branch",
                format!("Delete local branch {}?{unmerged_note}", local.short_name),
                GitOp::DeleteBranch {
                    name: local.short_name.clone(),
                    force: false,
                },
            ));
        }
        let remote_ref = entry.remotes.first()?;
        let RefKind::RemoteBranch { remote } = &remote_ref.kind else {
            return None;
        };
        Some(Modal::confirm(
            "Delete remote branch",
            format!(
                "Delete {} on remote {remote}?\nThis runs `git push {remote} --delete {}`.",
                remote_ref.short_name,
                remote_ref.branch_name()
            ),
            GitOp::DeleteRemoteBranch {
                remote: remote.clone(),
                branch: remote_ref.branch_name().to_string(),
            },
        ))
    }

    /// The remote tags are pushed to and deleted from: `origin` if there is
    /// one, otherwise the first remote with branches.
    fn tag_remote(&self) -> Option<String> {
        let mut remotes = self
            .entries
            .iter()
            .flat_map(|e| e.remotes.iter())
            .filter_map(|r| match &r.kind {
                RefKind::RemoteBranch { remote } => Some(remote.as_str()),
                _ => None,
            });
        let first = remotes.next()?;
        let preferred = std::iter::once(first)
            .chain(remotes)
            .find(|r| *r == tt_git_core::branches::PREFERRED_REMOTE);
        Some(preferred.unwrap_or(first).to_string())
    }

    /// Asks before deleting tag `name`: `y` here only, or with a remote,
    /// `r` there too.
    fn delete_tag_modal(&self, name: String) -> Modal {
        let local = GitOp::DeleteTag {
            name: name.clone(),
            remote: None,
        };
        let Some(remote) = self.tag_remote() else {
            return Modal::confirm("Delete tag", format!("Delete local tag {name}?"), local);
        };
        Modal::confirm(
            "Delete tag",
            format!(
                "Delete local tag {name}?
r also deletes it on {remote} (`git push {remote} --delete refs/tags/{name}`)."
            ),
            local,
        )
        .confirm_or(
            'r',
            format!("here and on {remote}"),
            GitOp::DeleteTag {
                name,
                remote: Some(remote),
            },
        )
    }

    /// Commands that act on the selected tag.
    fn on_tag_command(&self, cmd: Command, ctx: &Ctx) -> EventState {
        let Some(tag) = self.selected_tag() else {
            return EventState::NotConsumed;
        };
        let name = tag.short_name.clone();
        match cmd {
            Command::Checkout => ctx.emit(Action::Notify(format!("n makes a branch from {name}"))),
            Command::NewBranch => ctx.emit(Action::OpenModal(Modal::prompt(
                format!("New branch from {name}"),
                "",
                PromptAction::CreateBranch {
                    start: name,
                    worktree: false,
                },
            ))),
            Command::Merge => ctx.emit(Action::OpenModal(Modal::confirm(
                "Merge",
                format!("Merge {name} into the current branch?"),
                GitOp::Merge { target: name },
            ))),
            Command::Reset => ctx.emit(Action::Reset {
                target: name.clone(),
                display: name,
            }),
            Command::Rebase => ctx.emit(Action::OpenModal(Modal::confirm(
                "Rebase",
                format!("Rebase the current branch onto {name}?"),
                GitOp::Rebase { onto: name },
            ))),
            Command::DeleteBranch => ctx.emit(Action::OpenModal(self.delete_tag_modal(name))),
            Command::RenameBranch => ctx.emit(Action::Notify("only local branches can be renamed".into())),
            Command::NewTag => ctx.emit(Action::OpenModal(Modal::new_tag(&name, tag.target.clone()))),
            Command::PushTag => ctx.emit(Action::Run(GitOp::PushTag { name })),
            Command::Copy => ctx.emit(Action::Copy(name)),
            _ => return EventState::NotConsumed,
        }
        EventState::Consumed
    }

    /// Commands that act on the selected stash.
    fn on_stash_command(&self, cmd: Command, ctx: &Ctx) -> EventState {
        let Some(stash) = self.selected_stash() else {
            return EventState::NotConsumed;
        };
        let (index, name) = (stash.index, stash.name());
        match cmd {
            Command::StashPop | Command::StashApply => ctx.emit(Action::Run(GitOp::StashApply {
                index,
                pop: cmd == Command::StashPop,
            })),
            Command::StashDrop => ctx.emit(Action::OpenModal(Modal::confirm(
                "Drop stash",
                format!("Drop {name} ({})? This cannot be undone.", stash.message),
                GitOp::StashDrop { index },
            ))),
            Command::NewBranch => ctx.emit(Action::OpenModal(Modal::prompt(
                format!("New branch from {name}"),
                "",
                PromptAction::StashBranch { index },
            ))),
            _ => return EventState::NotConsumed,
        }
        EventState::Consumed
    }

    /// Commands that act on the selected worktree.
    fn on_worktree_command(&self, cmd: Command, ctx: &Ctx) -> EventState {
        let Some(wt) = self.selected_worktree() else {
            return EventState::NotConsumed;
        };
        let name = self.name_at(self.cursor().selected).to_string();
        let notify = |msg: String| ctx.emit(Action::Notify(msg));
        match cmd {
            Command::OpenWorktree => {
                if wt.current {
                    notify("tt-git is already in this worktree".into());
                } else if wt.bare {
                    notify("that's the bare repository; it has no working tree to open".into());
                } else if wt.prunable.is_some() {
                    notify(format!("{name}'s folder is gone (d drops it from the list)"));
                } else {
                    ctx.emit(Action::OpenWorktree(wt.path.clone()));
                }
            }
            Command::RemoveWorktree => match remove_modal(wt, &name) {
                Ok(modal) => ctx.emit(Action::OpenModal(modal)),
                Err(why) => notify(why),
            },
            Command::NewBranch => match wt.branch.clone().or_else(|| wt.head.clone()) {
                Some(start) => {
                    let shown = wt
                        .branch
                        .clone()
                        .unwrap_or_else(|| start[..start.len().min(7)].to_string());
                    ctx.emit(Action::OpenModal(Modal::prompt(
                        format!("New branch from {shown}"),
                        "",
                        PromptAction::CreateBranch { start, worktree: true },
                    )))
                }
                None => notify(format!("{name} has no commit to start from")),
            },
            // Like `M` on a branch: the worktree's branch, or its commit
            // when it's detached.
            Command::Merge => {
                let target = wt.branch.clone().or_else(|| wt.head.clone());
                match target {
                    _ if wt.current => notify("that's the checked-out branch".into()),
                    Some(target) => {
                        let shown = wt
                            .branch
                            .clone()
                            .unwrap_or_else(|| target[..target.len().min(7)].to_string());
                        ctx.emit(Action::OpenModal(Modal::confirm(
                            "Merge",
                            format!("Merge {shown} into the current branch?"),
                            GitOp::Merge { target },
                        )))
                    }
                    None => notify(format!("{name} has no commit to merge")),
                }
            }
            Command::PushTag => {
                let entry = wt.branch.as_deref().and_then(|branch| {
                    self.entries
                        .iter()
                        .find(|e| e.local.as_ref().is_some_and(|l| l.short_name == branch))
                });
                match entry.map(|e| self.push_action(e)) {
                    Some(Ok(action)) => ctx.emit(action),
                    Some(Err(why)) => notify(why),
                    None => notify(format!("{name} has a detached HEAD; there's no branch to push")),
                }
            }
            // The absolute path, with Windows' own separators where git
            // printed forward slashes.
            Command::Copy => ctx.emit(Action::Copy(if cfg!(windows) {
                wt.path.display().to_string().replace('/', "\\")
            } else {
                wt.path.display().to_string()
            })),
            _ => return EventState::NotConsumed,
        }
        EventState::Consumed
    }

    /// What a worktree row says about its state: main, locked, missing,
    /// `↑n` for commits the base doesn't have, `✗n` for files merging it
    /// into the base would leave in conflict, and how many files have
    /// changes once that's counted.
    pub fn worktree_state(&self, wt: &Worktree) -> String {
        let mut parts = Vec::new();
        if wt.main {
            parts.push("main".to_string());
        }
        if wt.locked.is_some() {
            parts.push("locked".into());
        }
        if wt.prunable.is_some() {
            parts.push("missing".into());
        } else if !wt.bare {
            if let Some(&ahead) = self.worktree_ahead.get(&wt.path)
                && ahead > 0
            {
                parts.push(format!("↑{ahead}"));
            }
            let conflicts = self.conflict_mark(wt.head.as_deref());
            if !conflicts.is_empty() {
                parts.push(conflicts);
            }
            parts.push(match self.worktree_changes.get(&wt.path) {
                Some(Ok(0)) => "clean".into(),
                Some(Ok(n)) => format!("{n} changed"),
                Some(Err(_)) => "?".into(),
                None => "…".into(),
            });
        }
        parts.join(" · ")
    }

    /// Commands that act on the selected branch.
    fn on_entry_command(&self, cmd: Command, ctx: &Ctx) -> EventState {
        let Some(entry) = self.selected() else {
            return EventState::NotConsumed;
        };
        match cmd {
            Command::Checkout => {
                if !entry.is_head
                    && let Some(plan) = entry.checkout_plan()
                {
                    ctx.emit(Action::Run(GitOp::Checkout { plan, stash: false }));
                }
            }
            Command::NewBranch => ctx.emit(Action::OpenModal(Modal::prompt(
                format!("New branch from {}", Self::start_ref(entry)),
                "",
                PromptAction::CreateBranch {
                    start: Self::start_ref(entry),
                    worktree: false,
                },
            ))),
            Command::Merge | Command::Rebase => {
                if entry.is_head {
                    ctx.emit(Action::Notify("that's the checked-out branch".into()));
                } else {
                    let target = Self::start_ref(entry);
                    let modal = if cmd == Command::Merge {
                        Modal::confirm(
                            "Merge",
                            format!("Merge {target} into the current branch?"),
                            GitOp::Merge { target },
                        )
                    } else {
                        Modal::confirm(
                            "Rebase",
                            format!("Rebase the current branch onto {target}?"),
                            GitOp::Rebase { onto: target },
                        )
                    };
                    ctx.emit(Action::OpenModal(modal));
                }
            }
            Command::Reset => match Self::reset_target(entry) {
                Some(target) => ctx.emit(Action::Reset {
                    target: target.clone(),
                    display: target,
                }),
                None => ctx.emit(Action::Notify("that's the checked-out branch".into())),
            },
            Command::DeleteBranch => match self.delete_branch_modal(entry) {
                Ok(modal) => ctx.emit(Action::OpenModal(modal)),
                Err(why) => ctx.emit(Action::Notify(why)),
            },
            Command::RenameBranch => match &entry.local {
                Some(local) => ctx.emit(Action::OpenModal(Modal::prompt(
                    format!("Rename {}", local.short_name),
                    local.short_name.clone(),
                    PromptAction::RenameBranch {
                        old: local.short_name.clone(),
                    },
                ))),
                None => ctx.emit(Action::Notify("only local branches can be renamed".into())),
            },
            Command::NewTag => {
                let start = Self::start_ref(entry);
                ctx.emit(Action::OpenModal(Modal::new_tag(&start, start.clone())))
            }
            Command::FastForward => match Self::fast_forward(entry) {
                Ok(op) => ctx.emit(Action::Run(op)),
                Err(why) => ctx.emit(Action::Notify(why)),
            },
            // `P` pushes the selected tag on the Tags tab, the selected branch here.
            Command::PushTag => match self.push_action(entry) {
                Ok(action) => ctx.emit(action),
                Err(why) => ctx.emit(Action::Notify(why)),
            },
            Command::Copy => ctx.emit(Action::Copy(entry.name.clone())),
            _ => return EventState::NotConsumed,
        }
        EventState::Consumed
    }

    /// What `P` on `entry` does: push it, or, when the checked-out branch
    /// has commits to push too, ask which one to push (`y` this one, `c`
    /// the checked-out one).
    fn push_action(&self, entry: &BranchEntry) -> Result<Action, String> {
        let op = Self::push(entry)?;
        let Some(head) = self.entries.iter().find(|e| e.is_head && !entry.is_head) else {
            return Ok(Action::Run(op));
        };
        let (Some(selected), Some(current)) = (
            entry.local.as_ref().and_then(Self::unpushed),
            head.local.as_ref().and_then(Self::unpushed),
        ) else {
            return Ok(Action::Run(op));
        };
        let (name, head) = (&entry.name, &head.name);
        Ok(Action::OpenModal(
            Modal::confirm(
                "Push",
                format!(
                    "{name} ({selected}) and {head}, the checked-out branch ({current}), both have commits to push.\nPush {name}?"
                ),
                op,
            )
            .confirm_or('c', format!("push {head}"), GitOp::Push),
        ))
    }

    /// What `local` has to push, `↑n` or "not pushed yet", or `None`
    /// when it's level with its upstream or tracks a local branch.
    fn unpushed(local: &GitRef) -> Option<String> {
        match local.upstream.as_deref() {
            None => Some("not pushed yet".into()),
            Some(up) if up.starts_with("refs/heads/") => None,
            Some(_) => (local.ahead > 0).then(|| format!("↑{}", local.ahead)),
        }
    }

    /// The push of `entry`: the usual push for the checked-out branch, else
    /// a push of that branch to its upstream (or to a new one), or why
    /// there's nothing to push.
    fn push(entry: &BranchEntry) -> Result<GitOp, String> {
        if entry.is_head {
            return Ok(GitOp::Push);
        }
        let Some(local) = &entry.local else {
            let remotes: Vec<_> = entry.remotes.iter().map(|r| r.short_name.as_str()).collect();
            return Err(format!(
                "{} is only on the remote ({}); there's nothing local to push",
                entry.name,
                remotes.join(", ")
            ));
        };
        let name = &local.short_name;
        let upstream = local.upstream.as_deref();
        if let Some(other) = upstream.and_then(|up| up.strip_prefix("refs/heads/")) {
            return Err(format!(
                "{name} tracks local branch {other}; there's no remote to push it to"
            ));
        }
        Ok(GitOp::PushBranch {
            name: name.clone(),
            upstream: upstream.map(|up| up.strip_prefix("refs/remotes/").unwrap_or(up).to_string()),
        })
    }

    /// The fast-forward of `entry` to its upstream, or why there's none.
    /// Ahead/behind are from the last fetch, so only a branch that's ahead
    /// is refused here; the fetch itself refuses one that has diverged.
    fn fast_forward(entry: &BranchEntry) -> Result<GitOp, String> {
        let Some(local) = &entry.local else {
            return Err("only local branches can be fast-forwarded".into());
        };
        let name = &local.short_name;
        if entry.is_head {
            return Err(format!("{name} is checked out; pull it instead"));
        }
        let Some(upstream) = &local.upstream else {
            return Err(format!("{name} has no upstream to fast-forward to"));
        };
        let upstream = upstream
            .strip_prefix("refs/remotes/")
            .or_else(|| upstream.strip_prefix("refs/heads/"))
            .unwrap_or(upstream);
        if local.upstream_gone {
            return Err(format!("{name}'s upstream {upstream} is gone"));
        }
        match (local.ahead, local.behind) {
            (0, _) => Ok(GitOp::FastForward {
                name: name.clone(),
                upstream: upstream.to_string(),
            }),
            (ahead, 0) => Err(format!(
                "{name} is {ahead} ahead of {upstream}; there's nothing to fast-forward"
            )),
            (ahead, behind) => Err(format!(
                "{name} has diverged from {upstream} (↑{ahead} ↓{behind}); merge or rebase it instead"
            )),
        }
    }

    /// Name column width for tag and merged/unmerged rows: the longest name on
    /// screen, up to half the row if that leaves room for subjects, else
    /// everything but the author column.
    pub fn compared_name_width(&self, rows: &[usize], width: usize) -> usize {
        let room = width.saturating_sub(2 + 1 + DATE_WIDTH);
        let longest = rows.iter().map(|&i| self.row_name(i).width()).max().unwrap_or(0).max(8);
        let with_subject = longest.min(room / 2);
        if room.saturating_sub(with_subject + 1 + AUTHOR_WIDTH + 1) >= SUBJECT_MIN_WIDTH {
            with_subject
        } else {
            longest.min(room.saturating_sub(AUTHOR_WIDTH + 1).max(room / 2))
        }
    }

    pub fn empty_message(&self) -> String {
        let base = self.base.as_ref().map(|b| b.base.as_str());
        match (self.tab, base) {
            _ if self.len(self.tab) > 0 => "no matches".into(),
            (BranchTab::All, _) => "no branches".into(),
            (BranchTab::Tags, _) => "no tags".into(),
            (BranchTab::Stash, _) => "no stashes (s in the status pane stashes changes)".into(),
            (BranchTab::Worktrees, _) => "no worktrees".into(),
            (_, None) => "no base branch found; pick one".into(),
            (BranchTab::Unmerged, Some(base)) => format!("everything is merged into {base}"),
            (BranchTab::Merged, Some(base)) => format!("nothing is merged into {base} yet"),
        }
    }
}

/// Where the worktrees tab's paths are given from: the current directory
/// when it's inside the worktree tt-git runs in, else that worktree's root.
fn names_base(worktrees: &[Worktree]) -> PathBuf {
    let Some(current) = worktrees.iter().find(|w| w.current).or(worktrees.first()) else {
        return PathBuf::new();
    };
    let inside = |cwd: &Path| match (std::fs::canonicalize(cwd), std::fs::canonicalize(&current.path)) {
        (Ok(cwd), Ok(root)) => cwd.starts_with(root),
        _ => false,
    };
    match std::env::current_dir() {
        Ok(cwd) if inside(&cwd) => cwd,
        _ => current.path.clone(),
    }
}

/// `bytes` for people: `512 B`, `4.0 KB`, `1.2 GB` (powers of 1024).
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// The confirmation for removing `wt` (shown as `name`), or why it can't be.
fn remove_modal(wt: &Worktree, name: &str) -> Result<Modal, String> {
    if wt.main {
        return Err("the main worktree can't be removed".into());
    }
    if wt.current {
        return Err("tt-git is running in this worktree; open another one first".into());
    }
    if let Some(reason) = &wt.locked {
        let why = if reason.is_empty() {
            String::new()
        } else {
            format!(" ({reason})")
        };
        return Err(format!(
            "{name} is locked{why}; unlock it with git worktree unlock first"
        ));
    }
    let message = if wt.prunable.is_some() {
        format!("{name}'s folder is already gone.\nDrop it from git's list of worktrees?")
    } else {
        let branch = match &wt.branch {
            Some(b) => format!("Branch {b} stays."),
            None => "Its detached HEAD is only kept in the reflog.".to_string(),
        };
        format!(
            "Remove worktree {name}?\nIts folder is deleted. {branch}\n\
             (If it has uncommitted or untracked changes you will be asked again before they're deleted.)"
        )
    };
    Ok(Modal::confirm(
        "Remove worktree",
        message,
        GitOp::RemoveWorktree {
            path: wt.path.clone(),
            name: name.to_string(),
            branch: wt.branch.clone(),
            force: false,
            delete_branch: false,
        },
    ))
}

/// The confirmation for deleting `branch` while the worktree `wt` (shown as
/// `name`) has it checked out, or why it can't be deleted. git refuses to
/// delete a branch a worktree is using, so this removes the worktree first.
fn delete_with_worktree_modal(branch: &str, wt: &Worktree, name: &str) -> Result<Modal, String> {
    let at = wt.path.display();
    if wt.main {
        return Err(format!(
            "{branch} is checked out in the main worktree at {at}; check out another branch there first"
        ));
    }
    if let Some(reason) = &wt.locked {
        let why = if reason.is_empty() {
            String::new()
        } else {
            format!(" ({reason})")
        };
        return Err(format!(
            "{branch} is checked out in worktree {name}, which is locked{why}; unlock it with git worktree unlock first"
        ));
    }
    let folder = if wt.prunable.is_some() {
        "Its folder is already gone, so it's dropped from git's list of worktrees."
    } else {
        "Its folder is deleted."
    };
    Ok(Modal::confirm(
        "Delete branch",
        format!(
            "{branch} is checked out in worktree {name} at\n{at},\n\
             and git won't delete a branch a worktree is using.\n\n\
             Remove that worktree, then delete {branch}? {folder}\n\
             (If the worktree has uncommitted or untracked changes, or the branch is not fully merged, \
             you will be asked again.)"
        ),
        GitOp::RemoveWorktree {
            path: wt.path.clone(),
            name: name.to_string(),
            branch: Some(branch.to_string()),
            force: false,
            delete_branch: true,
        },
    ))
}

impl Component for BranchesPane {
    fn context(&self) -> Context {
        match self.tab {
            BranchTab::Stash => Context::Stash,
            BranchTab::Worktrees => Context::Worktrees,
            _ => Context::Branches,
        }
    }

    fn on_command(&mut self, cmd: Command, ctx: &Ctx) -> EventState {
        let len = self.visible.len();
        if self.cursor_mut().apply(cmd, len) {
            self.announce(ctx);
            return EventState::Consumed;
        }
        match cmd {
            Command::Filter => self.editing_filter = true,
            Command::Fetch => ctx.emit(Action::Run(GitOp::FetchAll)),
            Command::PruneGone if matches!(self.tab, BranchTab::All | BranchTab::Unmerged | BranchTab::Merged) => {
                ctx.emit(Action::Run(GitOp::PruneGone))
            }
            Command::NextTab => self.switch_tab(1, ctx),
            Command::PrevTab => self.switch_tab(BranchTab::ALL.len() - 1, ctx),
            Command::PickBase => ctx.emit(Action::OpenModal(self.base_picker())),
            _ if self.tab == BranchTab::Tags => return self.on_tag_command(cmd, ctx),
            _ if self.tab == BranchTab::Stash => return self.on_stash_command(cmd, ctx),
            _ if self.tab == BranchTab::Worktrees => return self.on_worktree_command(cmd, ctx),
            _ => return self.on_entry_command(cmd, ctx),
        }
        EventState::Consumed
    }

    fn commands(&self) -> &[Command] {
        if self.tab == BranchTab::Stash {
            return &[
                Command::StashPop,
                Command::StashApply,
                Command::StashDrop,
                Command::NewBranch,
                Command::ExpandDetails,
                Command::NextTab,
                Command::PrevTab,
                Command::Filter,
            ];
        }
        if self.tab == BranchTab::Tags {
            return &[
                Command::NextTab,
                Command::PrevTab,
                Command::NewBranch,
                Command::NewTag,
                Command::PushTag,
                Command::DeleteBranch,
                Command::Fetch,
                Command::Filter,
                Command::Merge,
                Command::Rebase,
                Command::Reset,
                Command::Copy,
            ];
        }
        if self.tab == BranchTab::Worktrees {
            return &[
                Command::OpenWorktree,
                Command::NewBranch,
                Command::RemoveWorktree,
                Command::Merge,
                Command::PushTag,
                Command::Copy,
                Command::NextTab,
                Command::PrevTab,
                Command::Filter,
            ];
        }
        &[
            Command::Checkout,
            Command::NextTab,
            Command::PrevTab,
            Command::PickBase,
            Command::NewBranch,
            Command::NewTag,
            Command::DeleteBranch,
            Command::RenameBranch,
            Command::Fetch,
            Command::PruneGone,
            Command::FastForward,
            Command::PushTag,
            Command::Filter,
            Command::Merge,
            Command::Rebase,
            Command::Reset,
            Command::Copy,
        ]
    }

    /// `P` pushes the selected tag on the Tags tab and the selected branch
    /// everywhere else.
    fn label(&self, cmd: Command) -> &'static str {
        match cmd {
            Command::PushTag if self.tab != BranchTab::Tags => "push branch",
            _ => cmd.label(),
        }
    }

    fn on_click(&mut self, row: usize, ctx: &Ctx) {
        let len = self.visible.len();
        if self.cursor_mut().click(row, len) {
            self.announce(ctx);
        }
    }

    /// As enter does: check the branch or tag out, show the stash, open
    /// the worktree.
    fn double_click(&self, row: usize) -> Option<Command> {
        if self.cursor().offset + row >= self.visible.len() {
            return None;
        }
        Some(match self.tab {
            BranchTab::Stash => Command::ExpandDetails,
            BranchTab::Worktrees => Command::OpenWorktree,
            _ => Command::Checkout,
        })
    }

    fn on_click_part(&mut self, part: PanePart, ctx: &Ctx) -> bool {
        let PanePart::Tab(tab) = part else {
            return false;
        };
        if tab != self.tab {
            self.select_tab(tab, ctx);
        }
        true
    }

    fn wants_text_input(&self) -> bool {
        self.editing_filter
    }

    fn on_text_key(&mut self, key: KeyCombo, ctx: &Ctx) {
        match key.code {
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Esc => {
                self.editing_filter = false;
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                delete_word(&mut self.filter);
                self.refilter();
            }
            KeyCode::Up | KeyCode::Down => {
                let cmd = if key.code == KeyCode::Up {
                    Command::MoveUp
                } else {
                    Command::MoveDown
                };
                let len = self.visible.len();
                self.cursor_mut().apply(cmd, len);
                self.announce(ctx);
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.filter.push(c);
                self.cursor_mut().selected = 0;
                self.refilter();
            }
            _ => {}
        }
    }
}
