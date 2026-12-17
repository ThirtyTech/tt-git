//! A discovered repository and its read operations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::{Regex, RegexBuilder};

use crate::branches::AheadBehind;
use crate::git::{GitCli, GitError, Result};
use crate::model::{
    BranchHistory, Checkout, Commit, CommitFile, Drawn, FilteredLog, GitRef, Head, Oid, Parents, RefKind, Stash,
    Status, Worktree,
};
use crate::parse;

/// Repo-local git config key holding the picked base branch.
pub const BASE_BRANCH_KEY: &str = "tt-git.baseBranch";

/// Folder, in the main working tree, that new worktrees are created in.
pub const WORKTREE_DIR: &str = ".worktrees";

/// Which commits the graph loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogScope {
    /// Every ref (`--all`), minus the stash.
    All,
    /// HEAD plus, when given, its upstream (full ref name) so incoming
    /// commits are visible.
    Head { upstream: Option<String> },
}

/// The order a log lists its commits in. Both list every child before its
/// parents, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LogOrder {
    /// `--topo-order`: a branch's commits together, each merge's merged-in
    /// commits listed before the line it was merged into.
    #[default]
    Topo,
    /// `--date-order`: by commit date, so the commits of branches worked
    /// on at the same time are interleaved.
    Date,
}

impl LogOrder {
    pub fn toggled(self) -> Self {
        match self {
            LogOrder::Topo => LogOrder::Date,
            LogOrder::Date => LogOrder::Topo,
        }
    }

    /// The `git log` option that lists commits in this order.
    pub fn flag(self) -> &'static str {
        match self {
            LogOrder::Topo => "--topo-order",
            LogOrder::Date => "--date-order",
        }
    }

    /// How it reads in config.toml (`graph.order`).
    pub fn key(self) -> &'static str {
        match self {
            LogOrder::Topo => "topo",
            LogOrder::Date => "date",
        }
    }
}

/// Narrows a log to some of its commits. Every part set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// `Name <email>` as [`Repo::authors`] lists it (after `.mailmap`).
    pub author: Option<String>,
    /// A path or pathspec; commits that didn't change it are left out.
    pub path: Option<String>,
    /// A regex for what `search_in` names; see [`message_regex`].
    pub message: Option<String>,
    /// What `message` is matched against.
    pub search_in: SearchIn,
    /// Leaves out merge commits, drawing what each one merged in the line
    /// it was merged into (see [`Drawn`](crate::Drawn)).
    pub no_merges: bool,
}

impl LogFilter {
    pub fn is_empty(&self) -> bool {
        self.author.is_none() && self.path.is_none() && self.message.is_none() && !self.no_merges
    }
}

/// What a [`LogFilter::message`] regex is matched against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchIn {
    /// The subject line.
    #[default]
    Subject,
    /// The whole message, `^` and `$` matching at each line.
    Message,
    /// Lines the commit adds or removes, as `git log -G` finds them: the
    /// pattern is git's POSIX extended regex.
    Diff,
}

impl SearchIn {
    pub const ALL: [SearchIn; 3] = [SearchIn::Subject, SearchIn::Message, SearchIn::Diff];

    pub fn label(self) -> &'static str {
        match self {
            SearchIn::Subject => "subject",
            SearchIn::Message => "message",
            SearchIn::Diff => "diff",
        }
    }

    /// The next choice, round again after the last.
    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }
}

/// Compiles a [`LogFilter::message`] pattern: ignoring case unless it has
/// a capital letter.
pub fn message_regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignores_case(pattern))
        .build()
}

/// Whether a search for `pattern` ignores case: when it has no capital letter.
pub fn ignores_case(pattern: &str) -> bool {
    !pattern.chars().any(char::is_uppercase)
}

/// [`message_regex`] for searching `search_in`: multi-line for the whole
/// message.
fn message_matcher(pattern: &str, search_in: SearchIn) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignores_case(pattern))
        .multi_line(search_in == SearchIn::Message)
        .build()
}

/// The `limit` subject prefixes used most in `summaries`, as message filter
/// patterns such as `^feat`. A prefix is the subject's first word when a `:`
/// follows it, after an optional `(scope)` and `!`: `feat(blame)!: x` counts
/// for `feat`. Emoji or `:shortcode:`s before the word stay part of it, so
/// `🤖 feat: x` counts for `^🤖 feat`. Ties go to the prefix seen first, so
/// pass the newest first.
pub fn message_prefixes<'a>(summaries: impl IntoIterator<Item = &'a str>, limit: usize) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for summary in summaries {
        let Some((lead, word)) = subject_prefix(summary) else {
            continue;
        };
        // The word is only letters, digits, `-` and `_`, so needs no escaping.
        let pattern = format!("^{}{}", regex::escape(lead), word.to_lowercase());
        match counts.iter_mut().find(|(p, _)| *p == pattern) {
            Some((_, n)) => *n += 1,
            None => counts.push((pattern, 1)),
        }
    }
    // Stable, so equal counts keep the order they were first seen in.
    counts.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    counts.into_iter().take(limit).map(|(p, _)| p).collect()
}

/// The emoji before it and `feat` in `🤖 feat(scope)!: subject`, or `None`
/// when there's no such prefix.
fn subject_prefix(summary: &str) -> Option<(&str, &str)> {
    let start = summary.len() - skip_decoration(summary).len();
    let (lead, rest) = summary.split_at(start);
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let (word, mut rest) = rest.split_at(end);
    if !word.starts_with(|c: char| c.is_alphabetic()) {
        return None;
    }
    if let Some(scope) = rest.strip_prefix('(') {
        rest = &scope[scope.find(')')? + 1..];
    }
    rest = rest.strip_prefix('!').unwrap_or(rest);
    rest.starts_with(':').then_some((lead, word))
}

/// `text` after any leading emoji, `:shortcode:`s and spaces.
fn skip_decoration(mut text: &str) -> &str {
    loop {
        let shortcode = text.strip_prefix(':').and_then(|t| {
            let end = t.find(':')?;
            let name = &t[..end];
            let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_+-".contains(c));
            ok.then(|| &t[end + 1..])
        });
        text = match (shortcode, text.chars().next()) {
            (Some(rest), _) => rest,
            (None, Some(c)) if c.is_whitespace() || (!c.is_ascii() && !c.is_alphanumeric()) => &text[c.len_utf8()..],
            _ => return text,
        };
    }
}

#[derive(Debug, Clone)]
pub struct Repo {
    git: GitCli,
    root: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
    /// Where `discover` was pointed, relative to `root`, with a trailing
    /// `/`; `None` at the root.
    start_prefix: Option<String>,
    /// git turned out too old for something tried in one command, so it's
    /// done the old way from then on.
    old_git: Arc<OldGit>,
}

/// What [`Repo::old_git`] found missing.
#[derive(Debug, Default)]
struct OldGit {
    /// `for-each-ref`'s `%(ahead-behind:…)` (git 2.41).
    ahead_behind: AtomicBool,
    /// `merge-tree --write-tree --stdin` (git 2.40).
    merge_tree: AtomicBool,
}

impl Repo {
    /// Finds the repository containing `path`. `git` supplies the runner
    /// configuration (env, shared log); its directory is replaced.
    pub fn discover(path: &Path, git: &GitCli) -> Result<Self> {
        let probe = git.in_dir(path);
        let out = probe
            .run(&[
                "rev-parse",
                "--show-toplevel",
                "--absolute-git-dir",
                "--git-common-dir",
                "--show-prefix",
            ])
            .map_err(|e| match e {
                GitError::Failed { ref stderr, .. } if stderr.contains("not a git repository") => {
                    GitError::NotARepo(path.to_path_buf())
                }
                other => other,
            })?;
        let text = out.stdout_str();
        let mut lines = text.lines();
        let (Some(root), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next()) else {
            // A bare repo prints no toplevel; we need a working tree.
            return Err(GitError::NotARepo(path.to_path_buf()));
        };
        // An empty line at the root.
        let start_prefix = lines.next().filter(|p| !p.is_empty()).map(str::to_string);
        let root = PathBuf::from(root);
        let git_dir = PathBuf::from(git_dir);
        let common = PathBuf::from(common);
        let common_dir = if common.is_absolute() {
            common
        } else {
            path.join(common)
        };
        Ok(Self {
            git: git.in_dir(&root),
            root,
            git_dir,
            common_dir,
            start_prefix,
            old_git: Arc::default(),
        })
    }

    pub fn git(&self) -> &GitCli {
        &self.git
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder `discover` was given, relative to the root and ending in
    /// `/` (`apps/web/`), when it was below the root.
    pub fn start_prefix(&self) -> Option<&str> {
        self.start_prefix.as_deref()
    }

    /// Directory name of the working tree.
    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The shared `.git` directory (differs from `git_dir` in linked worktrees).
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// The main working tree's root: the same as [`root`](Self::root)
    /// except inside a linked worktree.
    pub fn main_root(&self) -> &Path {
        match self.common_dir.parent() {
            Some(parent) if self.common_dir.file_name().is_some_and(|n| n == ".git") => parent,
            _ => &self.root,
        }
    }

    /// Where [`create_worktree`](Self::create_worktree) puts branch `name`:
    /// `.worktrees/<name>` in the main working tree.
    pub fn worktree_path(&self, name: &str) -> PathBuf {
        self.main_root().join(WORKTREE_DIR).join(name)
    }

    /// Every working tree of the repository, the main one first and the
    /// linked ones newest first, with the one this repo was opened in marked
    /// [`current`](Worktree::current).
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let out = self.git.run(&["worktree", "list", "--porcelain"])?;
        let mut worktrees = parse::parse_worktrees(&out.stdout);
        for wt in &mut worktrees {
            wt.current = same_path(&wt.path, &self.root);
        }
        // Git lists linked worktrees by their admin folder's name.
        let linked = worktrees.iter().position(|w| !w.main).unwrap_or(worktrees.len());
        worktrees[linked..].sort_by_cached_key(|w| std::cmp::Reverse(worktree_created(&w.path)));
        Ok(worktrees)
    }

    /// How many files have uncommitted changes (untracked ones included) in
    /// the working tree at `path`, another worktree of this repository.
    pub fn worktree_changes(&self, path: &Path) -> Result<usize> {
        let out = self.git.in_dir(path).run(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])?;
        Ok(parse::parse_status(&out.stdout)?.entries.len())
    }

    pub fn head(&self) -> Result<Head> {
        let branch = match self.git.run(&["symbolic-ref", "-q", "--short", "HEAD"]) {
            Ok(out) => Some(out.stdout_str().trim().to_string()),
            Err(GitError::Failed { .. }) => None,
            Err(e) => return Err(e),
        };
        let oid = match self.git.run(&["rev-parse", "-q", "--verify", "HEAD^{commit}"]) {
            Ok(out) => Some(out.stdout_str().trim().to_string()),
            Err(GitError::Failed { .. }) => None,
            Err(e) => return Err(e),
        };
        match (branch, oid) {
            (Some(name), Some(oid)) => Ok(Head::Branch { name, oid }),
            (Some(name), None) => Ok(Head::Unborn { name }),
            (None, Some(oid)) => Ok(Head::Detached { oid }),
            (None, None) => Err(GitError::Parse("HEAD is neither a branch nor a commit".into())),
        }
    }

    pub fn remotes(&self) -> Result<Vec<String>> {
        let out = self.git.run(&["remote"])?;
        Ok(out
            .stdout_str()
            .lines()
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .collect())
    }

    /// What [`remotes`](Self::remotes) and
    /// [`base_branch_setting`](Self::base_branch_setting) return, read with
    /// one `git config` instead of two commands.
    pub fn remote_config(&self) -> Result<RemoteConfig> {
        // Keys come out with the section and variable names lowercased.
        let pattern = "^(remote\\..*|tt-git\\.basebranch)$";
        match self.git.run(&["config", "-z", "--get-regexp", pattern]) {
            Ok(out) => {
                let (remotes, base_branch) = parse::parse_remote_config(&out.stdout);
                Ok(RemoteConfig { remotes, base_branch })
            }
            // Nothing matched.
            Err(GitError::Failed { code, .. }) if code == "1" => Ok(RemoteConfig::default()),
            Err(e) => Err(e),
        }
    }

    /// Local branches, remote-tracking branches and tags.
    pub fn refs(&self) -> Result<Vec<GitRef>> {
        let remotes = self.remotes()?;
        Ok(self.refs_with_authors(&remotes)?.0)
    }

    /// [`refs`](Self::refs) given the remote names, plus the author of each
    /// ref's commit as `Name <email>` (before `.mailmap`), by full ref name,
    /// for [`ref_authors_of`](Self::ref_authors_of).
    pub fn refs_with_authors(&self, remotes: &[String]) -> Result<(Vec<GitRef>, parse::RefAuthors)> {
        let out = self.git.run(&[
            "for-each-ref",
            parse::REF_FORMAT,
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ])?;
        parse::parse_refs_with_authors(&out.stdout, remotes)
    }

    /// The base branch picked for this repo (`tt-git.baseBranch`), if any.
    pub fn base_branch_setting(&self) -> Option<String> {
        let out = self.git.run(&["config", "--get", BASE_BRANCH_KEY]).ok()?;
        let name = out.stdout_str().trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// git's `core.editor`, if set.
    pub fn core_editor(&self) -> Option<String> {
        let out = self.git.run(&["config", "--get", "core.editor"]).ok()?;
        let cmd = out.stdout_str().trim().to_string();
        (!cmd.is_empty()).then_some(cmd)
    }

    /// `path`'s contents as of `rev`, and `rev`'s short commit id.
    pub fn file_at(&self, rev: &str, path: &str) -> Result<(Vec<u8>, String)> {
        let commit = format!("{rev}^{{commit}}");
        let short = self.git.run(&["rev-parse", "--short", &commit])?.stdout_str();
        let blob = self.git.run(&["cat-file", "blob", &format!("{rev}:{path}")])?;
        Ok((blob.stdout, short.trim().to_string()))
    }

    /// Full names of the refs under `prefix` (e.g. `refs/remotes/origin/`)
    /// that are merged into `base`.
    pub fn merged_refs(&self, base: &str, prefix: &str) -> Result<HashSet<String>> {
        let merged = format!("--merged={base}");
        let out = self
            .git
            .run(&["for-each-ref", "--format=%(refname)", &merged, prefix])?;
        Ok(out
            .stdout_str()
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// How far `rev` is from `base` (`git rev-list --left-right --count base...rev`).
    pub fn ahead_behind(&self, base: &str, rev: &str) -> Result<AheadBehind> {
        let range = format!("{base}...{rev}");
        let out = self.git.run(&["rev-list", "--left-right", "--count", &range, "--"])?;
        let text = out.stdout_str();
        let mut counts = text.split_whitespace().map(str::parse::<u32>);
        match (counts.next(), counts.next()) {
            (Some(Ok(behind)), Some(Ok(ahead))) => Ok(AheadBehind { ahead, behind }),
            _ => Err(GitError::Parse(format!("bad rev-list count {:?}", text.trim()))),
        }
    }

    /// [`ahead_behind`](Self::ahead_behind) for several refs in one
    /// `for-each-ref`, given as (full name, target commit) pairs, keyed by
    /// full name. Refs left out are ones it couldn't compare (or that no
    /// longer point at the given target), for asking `ahead_behind` about;
    /// `None` when it can't be done in one go (git before 2.41, or a ref
    /// that isn't a commit).
    pub fn ahead_behind_many(&self, base: &str, refs: &[(&str, &str)]) -> Option<HashMap<String, AheadBehind>> {
        // The atom's argument ends at the first ')'.
        if self.old_git.ahead_behind.load(Ordering::Relaxed) || base.contains(['(', ')', '%']) {
            return None;
        }
        let format = format!("--format=%(refname)%00%(objectname)%00%(*objectname)%00%(ahead-behind:{base})");
        let mut args = vec!["for-each-ref", &format];
        args.extend(refs.iter().map(|(name, _)| *name));
        let out = match self.git.run(&args) {
            Ok(out) => out,
            Err(e) => {
                if e.stderr().is_some_and(|s| s.contains("unknown field name")) {
                    self.old_git.ahead_behind.store(true, Ordering::Relaxed);
                }
                return None;
            }
        };
        let text = out.stdout_str();
        let mut found = HashMap::new();
        for line in text.lines() {
            let f: Vec<&str> = line.split('\0').collect();
            let [name, oid, peeled, counts] = f.as_slice() else {
                continue;
            };
            let target = if peeled.is_empty() { oid } else { peeled };
            // A pattern also matches refs under it, so only exact names count.
            if !refs.iter().any(|(n, t)| n == name && t == target) {
                continue;
            }
            let mut counts = counts.split_whitespace().map(str::parse::<u32>);
            if let (Some(Ok(ahead)), Some(Ok(behind)), None) = (counts.next(), counts.next(), counts.next()) {
                found.insert(name.to_string(), AheadBehind { ahead, behind });
            }
        }
        Some(found)
    }

    /// The files merging each of `tips` into `base` (all commit ids) would
    /// leave in conflict, keyed by tip, empty for a tip that merges cleanly.
    /// Nothing is checked out: it's one `git merge-tree --write-tree --stdin`,
    /// and the objects that writes go to a scratch directory that's deleted
    /// afterwards, so the repository is left as it was. `None` when git is
    /// too old (before 2.40).
    pub fn merge_conflicts(&self, base: &str, tips: &[&str]) -> Result<Option<HashMap<String, Vec<String>>>> {
        if self.old_git.merge_tree.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if tips.is_empty() {
            return Ok(Some(HashMap::new()));
        }
        let scratch = ScratchDir::new()?;
        let objects = self.common_dir.join("objects");
        let git = self.git.clone().with_env([
            ("GIT_OBJECT_DIRECTORY", scratch.0.as_os_str()),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects.as_os_str()),
        ]);
        let input: String = tips.iter().map(|tip| format!("{base} {tip}\n")).collect();
        let args = [
            "merge-tree",
            "--write-tree",
            "--stdin",
            "--name-only",
            "-z",
            "--no-messages",
        ];
        let out = match git.run_with_stdin(&args, Some(input.as_bytes())) {
            Ok(out) => out,
            Err(e) => {
                // 2.38–2.39 know --write-tree but not --stdin; older ones neither.
                if e.stderr()
                    .is_some_and(|s| s.contains("unknown option") || s.contains("usage:"))
                {
                    self.old_git.merge_tree.store(true, Ordering::Relaxed);
                    return Ok(None);
                }
                return Err(e);
            }
        };
        let merges = parse::parse_merge_tree_stdin(&out.stdout)
            .filter(|merges| merges.len() == tips.len())
            .ok_or_else(|| GitError::Parse("merge-tree gave a result per line it wasn't given".into()))?;
        Ok(Some(tips.iter().map(|t| t.to_string()).zip(merges).collect()))
    }

    /// Author of each tip under `prefix`, keyed by full ref name, with names
    /// mapped through `.mailmap`.
    pub fn ref_authors(&self, prefix: &str) -> Result<HashMap<String, String>> {
        let out = self.git.run(&[
            "for-each-ref",
            "--format=%(refname)%00%(authorname)%00%(authoremail)",
            prefix,
        ])?;
        let text = out.stdout_str();
        let rows: Vec<(&str, String)> = text
            .lines()
            .filter_map(|l| {
                let mut f = l.split('\0');
                let (name, author, email) = (f.next()?, f.next()?, f.next().unwrap_or(""));
                Some((name, parse::contact(author, email)))
            })
            .collect();
        Ok(self.map_ref_authors(&rows))
    }

    /// [`ref_authors`](Self::ref_authors) from the authors
    /// [`refs_with_authors`](Self::refs_with_authors) read, which must
    /// include every ref under `prefix`; only `.mailmap` needs git.
    pub fn ref_authors_of(&self, authors: &[(String, String)], prefix: &str) -> Result<HashMap<String, String>> {
        if prefix.contains(['*', '?', '[', '\\']) {
            // A pattern for-each-ref would glob-match.
            return self.ref_authors(prefix);
        }
        let rows: Vec<(&str, String)> = authors
            .iter()
            .filter(|(name, _)| ref_pattern_matches(prefix, name))
            .map(|(name, contact)| (name.as_str(), contact.clone()))
            .collect();
        Ok(self.map_ref_authors(&rows))
    }

    /// (full name, `Name <email>`) rows to (full name, mapped name).
    fn map_ref_authors(&self, rows: &[(&str, String)]) -> HashMap<String, String> {
        let mut contacts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
        contacts.sort_unstable();
        contacts.dedup();
        let mapped = self.mailmap(&contacts);
        rows.iter()
            .map(|(name, contact)| {
                let contact = mapped.get(contact.as_str()).map_or(contact.as_str(), String::as_str);
                let author = contact.rsplit_once(" <").map_or(contact, |(n, _)| n);
                (name.to_string(), author.to_string())
            })
            .collect()
    }

    /// `git check-mailmap` for each `Name <email>`; contacts git can't map
    /// are left out.
    fn mailmap(&self, contacts: &[&str]) -> HashMap<String, String> {
        if contacts.is_empty() {
            return HashMap::new();
        }
        // All at once on stdin. As arguments, a contact starting with '-'
        // reads as an option and fails its batch, and one git can't parse
        // fails its batch too; batches keep those results.
        if !contacts.iter().any(|c| c.starts_with('-')) {
            let mut input = Vec::new();
            for contact in contacts {
                input.extend_from_slice(contact.as_bytes());
                input.push(b'\n');
            }
            if let Ok(out) = self.git.run_with_stdin(&["check-mailmap", "--stdin"], Some(&input)) {
                return contacts
                    .iter()
                    .zip(out.stdout_str().lines())
                    .map(|(from, to)| (from.to_string(), to.to_string()))
                    .collect();
            }
        }
        let mut mapped = HashMap::new();
        // Batches keep the command line short (Windows caps it at 32K).
        for chunk in contacts.chunks(100) {
            let mut args = vec!["check-mailmap"];
            args.extend(chunk);
            let Ok(out) = self.git.run(&args) else {
                continue;
            };
            for (from, to) in chunk.iter().zip(out.stdout_str().lines()) {
                mapped.insert(from.to_string(), to.to_string());
            }
        }
        mapped
    }

    pub fn status(&self) -> Result<Status> {
        let out = self
            .git
            .run(&["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all"])?;
        let mut status = parse::parse_status(&out.stdout)?;
        status.in_progress = self.in_progress();
        Ok(status)
    }

    /// Which multi-step operation, if any, is waiting to be continued.
    pub fn in_progress(&self) -> Option<crate::model::InProgress> {
        use crate::model::InProgress;
        let g = &self.git_dir;
        if g.join("rebase-merge").is_dir() || g.join("rebase-apply").is_dir() {
            Some(InProgress::Rebase)
        } else if g.join("MERGE_HEAD").is_file() {
            Some(InProgress::Merge)
        } else if g.join("CHERRY_PICK_HEAD").is_file() {
            Some(InProgress::CherryPick)
        } else if g.join("REVERT_HEAD").is_file() {
            Some(InProgress::Revert)
        } else {
            None
        }
    }

    /// Recent `checkout: moving from A to B` entries from HEAD's reflog,
    /// newest first. Empty when there is no reflog yet.
    pub fn checkouts(&self, limit: usize) -> Result<Vec<Checkout>> {
        let max = format!("--max-count={limit}");
        match self
            .git
            .run(&["log", "-g", "--date=unix", parse::REFLOG_FORMAT, &max, "HEAD", "--"])
        {
            Ok(out) => Ok(parse::parse_checkouts(&out.stdout)),
            Err(GitError::Failed { .. }) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// The stash list, newest first. Without a stash reflog there are none,
    /// and no git process is run to find that out.
    pub fn stashes(&self) -> Result<Vec<Stash>> {
        let dir = &self.common_dir;
        let reflog = dir.join("logs").join("refs").join("stash");
        if !dir.join("reftable").exists() && std::fs::metadata(&reflog).map_or(true, |m| m.len() == 0) {
            return Ok(Vec::new());
        }
        let out = self.git.run(&["stash", "list", parse::STASH_FORMAT])?;
        Ok(parse::parse_stashes(&out.stdout))
    }

    /// What `stash` holds, for the details pane: its message, then the
    /// changes to tracked files and any untracked files it saved, each as a
    /// diffstat and patch.
    pub fn stash_details(&self, stash: &Stash) -> Result<String> {
        let mut out = format!(
            "{}  {}

",
            stash.name(),
            stash.message
        );
        let show = |rev: &str| -> Result<String> {
            Ok(self
                .git
                .run(&[
                    "show",
                    "--format=",
                    "--stat",
                    "--patch",
                    "--diff-merges=first-parent",
                    rev,
                    "--",
                ])?
                .into_stdout_string())
        };
        out.push_str(&show(&stash.oid)?);
        if let Some(untracked) = &stash.untracked {
            out.push_str(
                "
── untracked ──
",
            );
            out.push_str(&show(untracked)?);
        }
        Ok(out)
    }

    /// Time of the most recent update to `full_ref` according to its reflog
    /// file, if it has one. A remote-tracking ref only counts your pushes:
    /// a fetch, pull or clone says when you heard of a commit, not when the
    /// branch changed, and background fetches would make every branch they
    /// move look just updated.
    pub fn ref_activity(&self, full_ref: &str) -> Option<i64> {
        let rel: PathBuf = full_ref.split('/').collect();
        let path = self.common_dir.join("logs").join(rel);
        let remote = full_ref.starts_with("refs/remotes/");
        let keep = |msg: &str| !remote || msg.starts_with("update by push");
        // Only the last kept line counts, so read just the end of the file,
        // and stop looking for a push that isn't in a remote ref's recent
        // entries.
        const WINDOW: u64 = 4096;
        let limit = if remote { 64 * 1024 } else { u64::MAX };
        let tail = std::fs::File::open(&path).and_then(|mut file| {
            let len = file.metadata()?.len();
            parse::tail_reflog_time(&mut file, len, WINDOW, limit, keep)
        });
        match tail {
            Ok(time) => time,
            // E.g. rewritten shorter (`reflog expire`) while being read.
            Err(_) => std::fs::read(path).ok().and_then(|c| parse::last_reflog_time(&c, keep)),
        }
    }

    /// Streams commits in topological order, newest first, stopping after
    /// `limit` or when `on_commit` returns `false`.
    pub fn stream_commits(&self, scope: &LogScope, limit: usize, on_commit: impl FnMut(Commit) -> bool) -> Result<()> {
        self.stream_commits_from(scope, LogOrder::Topo, 0, limit, on_commit)
    }

    /// Like [`stream_commits`](Self::stream_commits), leaving out the first
    /// `skip` of the `limit` commits: with the same refs, the commits a
    /// load with a smaller limit stopped before. Listed in `order`.
    pub fn stream_commits_from(
        &self,
        scope: &LogScope,
        order: LogOrder,
        skip: usize,
        limit: usize,
        on_commit: impl FnMut(Commit) -> bool,
    ) -> Result<()> {
        let mut args = log_args(order, limit.saturating_sub(skip));
        if skip > 0 {
            // git counts --max-count after skipping.
            args.push(format!("--skip={skip}"));
        }
        if !self.push_scope(&mut args, scope)? {
            return Ok(());
        }
        args.push("--".into());
        self.stream_log(&args, on_commit)
    }

    /// The stored state of everything a log's starting points and history
    /// are read from: every ref (loose and packed, the stash included),
    /// every worktree's HEAD and per-worktree refs, and the shallow and
    /// graft lists that cut history short. Equal results mean a log of HEAD,
    /// of any ref or of `--all` would list the same commits. Reflogs and
    /// pseudorefs such as FETCH_HEAD are left out.
    ///
    /// Reads files only, with no git process, so it's cheap enough to take
    /// before every log. `None` when it can't tell: refs stored as a
    /// reftable, or a file that couldn't be read.
    pub fn ref_fingerprint(&self) -> Option<Vec<u8>> {
        let dir = &self.common_dir;
        if dir.join("reftable").exists() {
            return None;
        }
        let mut out = Vec::new();
        for name in ["HEAD", "packed-refs", "shallow", "info/grafts"] {
            fingerprint_file(&mut out, dir, Path::new(name)).ok()?;
        }
        fingerprint_tree(&mut out, dir, Path::new("refs")).ok()?;
        // Linked worktrees' HEADs and their own refs (bisect and the like).
        for id in sorted_entries(&dir.join("worktrees")).ok()? {
            if !id.file_type().ok()?.is_dir() {
                continue;
            }
            let rel = Path::new("worktrees").join(id.file_name());
            fingerprint_file(&mut out, dir, &rel.join("HEAD")).ok()?;
            fingerprint_tree(&mut out, dir, &rel.join("refs")).ok()?;
        }
        Some(out)
    }

    /// Up to `limit` commits of `scope` that match `filter`, in topological
    /// order. Parents are git's: a path filter rewrites them to the nearest
    /// commit that changed the path, and an author or message filter keeps
    /// the real ones, so they may name commits not in the result.
    pub fn filtered_commits(&self, scope: &LogScope, filter: &LogFilter, limit: usize) -> Result<Vec<Commit>> {
        self.filtered_log(scope, filter, LogOrder::Topo, limit)
            .map(|log| log.commits)
    }

    /// [`filtered_commits`](Self::filtered_commits) in `order`, with how to
    /// draw the commits around the merges left out.
    pub fn filtered_log(
        &self,
        scope: &LogScope,
        filter: &LogFilter,
        order: LogOrder,
        limit: usize,
    ) -> Result<FilteredLog> {
        let diff = filter.message.as_deref().filter(|_| filter.search_in == SearchIn::Diff);
        let pattern = filter.message.as_deref().filter(|_| diff.is_none());
        let message = match pattern.map(|p| message_matcher(p, filter.search_in)).transpose() {
            Ok(message) => message,
            Err(e) => return Err(GitError::Refused(format!("invalid regex: {e}"))),
        };
        let whole = filter.search_in == SearchIn::Message && message.is_some();
        let mut args = log_args(order, limit);
        if whole {
            // The raw message after the subject; see `parse::split_message`.
            let format = args
                .iter_mut()
                .find(|a| a.starts_with("--format="))
                .expect("has a format");
            format.push_str(parse::MESSAGE_FIELD);
        }
        if message.is_some() || filter.no_merges {
            // The message is matched, or merges left out, here, so git lists
            // everything and the limit counts only the commits kept.
            args.retain(|a| !a.starts_with("--max-count="));
        }
        if let Some(pattern) = diff {
            // git matches the lines each commit adds or removes.
            args.push(format!("-G{pattern}"));
            if ignores_case(pattern) {
                args.push("--regexp-ignore-case".into());
            }
        }
        if let Some(author) = &filter.author {
            // --use-mailmap so the match is against the mapped identity
            // that %aN/%aE (and `authors`) show.
            args.extend([
                "--use-mailmap".into(),
                "--fixed-strings".into(),
                format!("--author={author}"),
            ]);
        }
        if filter.path.is_some() {
            // Without it %P shows the real parents, which mostly aren't listed.
            args.push("--parents".into());
        }
        if !self.push_scope(&mut args, scope)? {
            return Ok(FilteredLog::default());
        }
        args.push("--".into());
        args.extend(filter.path.clone());
        let mut commits = Vec::new();
        // Every commit git listed, merges included, children first: what
        // the hidden merges are worked out from.
        let mut walked: Vec<(Oid, Parents)> = Vec::new();
        let mut merges: HashSet<Oid> = HashSet::new();
        self.stream_log(&args, |mut c| {
            if filter.no_merges {
                walked.push((c.oid, c.parents.clone()));
                if c.is_merge() {
                    merges.insert(c.oid);
                    return true;
                }
            }
            let matched = match &message {
                None => true,
                Some(re) if whole => {
                    let (summary, raw) = parse::split_message(&c.summary);
                    let matched = re.is_match(raw);
                    c.summary = summary.into();
                    matched
                }
                Some(re) => re.is_match(&c.summary),
            };
            if matched {
                commits.push(c);
            }
            commits.len() < limit
        })?;
        let drawn = if merges.is_empty() {
            Drawn::default()
        } else {
            let trunk = self.trunk()?;
            drawn_without_merges(&commits, &walked, &merges, &trunk)
        };
        Ok(FilteredLog { commits, drawn })
    }

    /// The commits on the base branch's first-parent line: the base picked
    /// for the repo or else the detected one, with its local or remote
    /// branch of the same name. HEAD's line when there's no base.
    fn trunk(&self) -> Result<HashSet<Oid>> {
        let refs = self.refs()?;
        let setting = self.base_branch_setting();
        let mut args = vec!["rev-list".to_string(), "--first-parent".to_string()];
        match crate::branches::resolve_base(&refs, setting.as_deref()) {
            Some(base) => args.extend(same_branch(&refs, base).map(|r| r.full_name.clone())),
            None => {
                if self.head()?.oid().is_none() {
                    return Ok(HashSet::new());
                }
                args.push("HEAD".into());
            }
        }
        args.push("--".into());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.git.run(&args)?;
        Ok(out.stdout_str().lines().filter_map(|l| l.parse().ok()).collect())
    }

    /// The newest commit of the base branch's line that a log of `scope`
    /// lists: where a graph that gives the base its own lane starts it.
    /// `setting` is the picked base branch, as
    /// [`base_branch_setting`](Self::base_branch_setting) gives it; without
    /// one it's the detected base. When the base's local or remote branch
    /// of the same name is ahead of it (commits not pushed, or not pulled),
    /// that one's tip counts. `None` when there's no base, or HEAD shares no
    /// history with it.
    pub fn base_tip(&self, setting: Option<&str>, scope: &LogScope) -> Result<Option<Oid>> {
        let refs = self.refs()?;
        let Some(base) = crate::branches::resolve_base(&refs, setting) else {
            return Ok(None);
        };
        let mut tip = base.target.as_str();
        for other in same_branch(&refs, base) {
            if other.target != tip && self.is_ancestor(tip, &other.target)? {
                tip = &other.target;
            }
        }
        let LogScope::Head { upstream } = scope else {
            return Ok(tip.parse().ok());
        };
        if self.head()?.oid().is_none() {
            return Ok(None);
        }
        // With several revisions after the first, the best commit the first
        // shares with any of them.
        let mut args = vec!["merge-base", tip, "HEAD"];
        args.extend(upstream.as_deref());
        match self.git.run(&args) {
            Ok(out) => Ok(out.stdout_str().trim().parse().ok()),
            Err(GitError::Failed { code, .. }) if code == "1" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Adds the revisions for `scope` to a log command line. `false` when
    /// there's nothing to log (HEAD is unborn).
    fn push_scope(&self, args: &mut Vec<String>, scope: &LogScope) -> Result<bool> {
        match scope {
            LogScope::All => {
                args.push("--exclude=refs/stash".into());
                // --all includes HEAD (even when detached) and, unlike an
                // explicit HEAD argument, does not fail on an unborn branch.
                args.push("--all".into());
            }
            LogScope::Head { upstream } => {
                if self.head()?.oid().is_none() {
                    return Ok(false);
                }
                args.push("HEAD".into());
                if let Some(up) = upstream {
                    args.push(up.clone());
                }
            }
        }
        Ok(true)
    }

    /// Everyone who authored a commit on any ref, as `Name <email>` after
    /// `.mailmap`, with their commit counts: most commits first.
    pub fn authors(&self) -> Result<Vec<(String, usize)>> {
        let args = [
            "log",
            "-z",
            "--use-mailmap",
            "--format=%aN <%aE>",
            "--exclude=refs/stash",
            "--all",
            "--",
        ];
        let mut counts: HashMap<String, usize> = HashMap::new();
        self.git.stream(&args, 0, |record| {
            let ident = String::from_utf8_lossy(record);
            let ident = ident.trim();
            if let Some(n) = counts.get_mut(ident) {
                *n += 1;
            } else if !ident.is_empty() {
                counts.insert(ident.to_string(), 1);
            }
            true
        })?;
        let mut authors: Vec<(String, usize)> = counts.into_iter().collect();
        authors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(authors)
    }

    /// Paths of the files in the index, relative to the root.
    pub fn tracked_files(&self) -> Result<Vec<String>> {
        let out = self.git.run(&["ls-files", "-z"])?;
        Ok(out
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect())
    }

    /// Runs `args` (a `git log -z` with [`parse::LOG_FORMAT`]), handing each
    /// commit to `on_commit` until it returns `false`.
    fn stream_log(&self, args: &[String], mut on_commit: impl FnMut(Commit) -> bool) -> Result<()> {
        let mut error = None;
        let mut idents = parse::Idents::default();
        self.git.stream(args, 0, |record| {
            if record.iter().all(|b| b.is_ascii_whitespace()) {
                return true;
            }
            match parse::parse_commit_interned(record, &mut idents) {
                Ok(c) => on_commit(c),
                Err(e) => {
                    error = Some(e);
                    false
                }
            }
        })?;
        match error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `git log` of `revs` with `options`, collected.
    fn log(&self, options: &[&str], revs: &[&str]) -> Result<Vec<Commit>> {
        let mut args: Vec<String> = vec!["log".into(), "-z".into(), parse::LOG_FORMAT.into()];
        args.extend(options.iter().map(|o| o.to_string()));
        args.extend(revs.iter().map(|r| r.to_string()));
        args.push("--".into());
        let mut commits = Vec::new();
        self.stream_log(&args, |c| {
            commits.push(c);
            true
        })?;
        Ok(commits)
    }

    /// Whether `ancestor` is reachable from `rev`.
    pub fn is_ancestor(&self, ancestor: &str, rev: &str) -> Result<bool> {
        match self.git.run(&["merge-base", "--is-ancestor", ancestor, rev]) {
            Ok(_) => Ok(true),
            Err(GitError::Failed { code, .. }) if code == "1" => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The commits `tip` made on its own against `base`: up to `limit` of its
    /// first-parent commits that aren't on the base, where it branched off,
    /// and the base commit that merged it in (or the base's tip, if it isn't
    /// merged). A branch fast-forwarded into the base, so that no commit of
    /// its own is left to show, is just its tip.
    pub fn branch_history(&self, tip: &str, base: &str, limit: usize) -> Result<BranchHistory> {
        let tip_commit = self
            .log(&["--no-walk"], &[tip])?
            .pop()
            .ok_or_else(|| GitError::Parse(format!("{tip} is not a commit")))?;
        let merge = if self.is_ancestor(tip, base)? {
            // The oldest commit on the base's first-parent line that has the
            // tip in it.
            let range = format!("{tip}..{base}");
            let out = self
                .git
                .run(&["rev-list", "--first-parent", "--ancestry-path", &range, "--"])?;
            let text = out.stdout_str();
            let merge = match text.lines().rfind(|l| !l.is_empty()) {
                Some(oid) => self.log(&["--no-walk"], &[oid])?.pop(),
                None => None,
            };
            match merge.filter(|m| m.parents.len() > 1 && m.parents[0] != tip_commit.oid) {
                Some(m) => Some(m),
                None => {
                    let mut only = tip_commit;
                    only.parents.clear();
                    return Ok(BranchHistory {
                        commits: vec![only],
                        ..BranchHistory::default()
                    });
                }
            }
        } else {
            None
        };
        let exclude = match &merge {
            Some(m) => format!("^{}", m.parents[0]),
            None => format!("^{base}"),
        };
        let max = format!("--max-count={limit}");
        let mut commits = self.log(&["--first-parent", "--topo-order", &max], &[tip, &exclude])?;
        let fork = match commits.last() {
            Some(last) if commits.len() < limit => last.parents.first().copied(),
            _ => None,
        };
        let fork_hex = fork.map(|f| f.hex());
        let mut extras = Vec::new();
        extras.extend(fork_hex.as_deref());
        if merge.is_none() {
            extras.push(base);
        }
        let mut extras = self.log(&["--no-walk=unsorted"], &extras)?.into_iter();
        let fork_commit = fork.as_ref().and_then(|_| extras.next());
        let shown: HashSet<Oid> = commits.iter().map(|c| c.oid).chain(fork).collect();
        for c in &mut commits {
            c.parents.retain(|p| shown.contains(p));
        }
        let merge_oid = merge.as_ref().map(|m| m.oid);
        match merge {
            Some(mut m) => {
                m.parents = fork.into_iter().chain([tip_commit.oid]).collect();
                commits.insert(0, m);
            }
            // While unmerged, the base's tip shows where the base is now,
            // unless it hasn't moved since the fork.
            None => {
                if let Some(mut b) = extras.next().filter(|b| Some(b.oid) != fork) {
                    b.parents = fork.into_iter().collect();
                    let at = commits
                        .iter()
                        .position(|c| c.commit_time < b.commit_time)
                        .unwrap_or(commits.len());
                    commits.insert(at, b);
                }
            }
        }
        if let Some(mut f) = fork_commit {
            f.parents.clear();
            commits.push(f);
        }
        Ok(BranchHistory {
            commits,
            fork,
            merge: merge_oid,
        })
    }

    /// Paths `oid` changed, compared with its first parent (renames detected).
    pub fn commit_files(&self, oid: &str) -> Result<Vec<CommitFile>> {
        let out = self.git.run(&[
            "show",
            "--format=",
            "-z",
            "--name-status",
            "-M",
            "--diff-merges=first-parent",
            oid,
            "--",
        ])?;
        Ok(parse::parse_name_status(&out.stdout))
    }

    /// The patch `oid` made to one of its [`commit_files`](Self::commit_files).
    pub fn commit_file_diff(&self, oid: &str, file: &CommitFile) -> Result<String> {
        let mut args = vec![
            "show",
            "--format=",
            "--patch",
            "-M",
            "--diff-merges=first-parent",
            oid,
            "--",
        ];
        args.push(&file.path);
        if let Some(orig) = &file.orig_path {
            args.push(orig);
        }
        Ok(self.git.run(&args)?.into_stdout_string())
    }

    /// Which commit last changed each line of `path`: as of `rev`, or in the
    /// working tree when `rev` is `None`. Follows lines moved or copied
    /// within a commit (`-M -C`), and skips the commits listed in
    /// `.git-blame-ignore-revs` when the repo has one and
    /// `blame.ignoreRevsFile` isn't set (git uses that itself when it is).
    pub fn blame(&self, rev: Option<&str>, path: &str) -> Result<crate::blame::Blame> {
        let mut args: Vec<String> = ["blame", "--porcelain", "-M", "-C"].map(String::from).to_vec();
        let ignore = self.root.join(".git-blame-ignore-revs");
        if ignore.is_file() && self.git.run(&["config", "--get", "blame.ignoreRevsFile"]).is_err() {
            args.push("--ignore-revs-file".into());
            args.push(ignore.to_string_lossy().into_owned());
        }
        args.extend(rev.map(String::from));
        args.push("--".into());
        args.push(path.into());
        let out = self.git.run(&args)?;
        Ok(crate::blame::Blame::parse_porcelain(&out.stdout))
    }

    /// When `path` last changed as of `rev` (`HEAD` when `None`): the author
    /// time, in Unix seconds, of the newest commit there that touched it.
    /// `None` when no commit has it.
    pub fn file_changed_at(&self, rev: Option<&str>, path: &str) -> Result<Option<i64>> {
        let out = self
            .git
            .run(&["log", "-1", "--format=%at", rev.unwrap_or("HEAD"), "--", path])?;
        Ok(out.into_stdout_string().trim().parse().ok())
    }

    /// How `path` as of `rev` stands against `HEAD`'s version of it,
    /// following it to its new name when it was renamed since.
    pub fn file_recency(&self, rev: &str, path: &str) -> Result<crate::blame::Recency> {
        use crate::blame::Recency;
        let blob = |rev: &str, path: &str| {
            let spec = format!("{rev}:{path}");
            let out = self.git.run(&["rev-parse", "--verify", "-q", spec.as_str()]).ok()?;
            Some(out.into_stdout_string().trim().to_string())
        };
        let mut paths = vec![path.to_string()];
        let mut head = blob("HEAD", path);
        if head.is_none()
            && let Some(renamed) = self.renamed_since(rev, path)?
        {
            head = blob("HEAD", &renamed);
            paths.push(renamed);
        }
        if head.is_some() && head == blob(rev, path) {
            return Ok(Recency::Latest);
        }
        if !self.is_ancestor(rev, "HEAD")? {
            return Ok(Recency::Elsewhere);
        }
        let range = format!("{rev}..HEAD");
        let mut args = vec!["rev-list", "--count", range.as_str(), "--"];
        args.extend(paths.iter().map(String::as_str));
        let count = self.git.run(&args)?.into_stdout_string().trim().parse().unwrap_or(0);
        Ok(Recency::Behind(count))
    }

    /// Where `path` at `rev` is in `HEAD` when it was renamed in between.
    fn renamed_since(&self, rev: &str, path: &str) -> Result<Option<String>> {
        let out = self
            .git
            .run(&["diff", "--name-status", "-M", "--diff-filter=R", "-z", rev, "HEAD"])?
            .into_stdout_string();
        // Each rename is `R<score>`, the old path and the new one.
        let fields: Vec<&str> = out.split('\0').collect();
        Ok(fields
            .chunks(3)
            .find(|c| c.len() == 3 && c[1] == path)
            .map(|c| c[2].to_string()))
    }

    /// The version of `path` before the one at `rev` (the working tree when
    /// `None`): the commit before the newest one that changed it, and the
    /// file's path there, following renames. From a working tree with
    /// changes to `path`, `HEAD`. `None` when there's nothing older.
    pub fn file_version_before(&self, rev: Option<&str>, path: &str) -> Result<Option<(String, String)>> {
        if rev.is_none() && self.path_changed(path)? {
            let committed = self.file_commits("HEAD", path, Some(1))?;
            return Ok(committed.into_iter().next().map(|(_, path)| ("HEAD".to_string(), path)));
        }
        Ok(self
            .file_commits(rev.unwrap_or("HEAD"), path, Some(2))?
            .into_iter()
            .nth(1))
    }

    /// The version of `path` after the one at `rev`, on the way to the one
    /// at `newest` (the working tree when `None`), where the file is
    /// `newest_path`: the oldest commit after `rev`'s version that changed
    /// it, and the file's path there. `None` when the next version is
    /// `newest`'s own.
    pub fn file_version_after(
        &self,
        rev: &str,
        path: &str,
        newest: Option<&str>,
        newest_path: &str,
    ) -> Result<Option<(String, String)>> {
        let Some((current, _)) = self.file_commits(rev, path, Some(1))?.into_iter().next() else {
            return Ok(None);
        };
        let range = format!("{current}..{}", newest.unwrap_or("HEAD"));
        let mut newer = self.file_commits(&range, newest_path, None)?;
        // The newest of them is `newest`'s own version, unless that's a
        // working tree with changes still to commit.
        if newer.len() == 1 && !(newest.is_none() && self.path_changed(newest_path)?) {
            return Ok(None);
        }
        Ok(newer.pop())
    }

    /// The commits in `revs` that changed `path`, newest first, each with
    /// the file's path there (following renames); at most `limit` of them.
    fn file_commits(&self, revs: &str, path: &str, limit: Option<usize>) -> Result<Vec<(String, String)>> {
        let limit = limit.map(|n| format!("-n{n}"));
        let mut args = vec!["log", "--follow", "--name-only", "--format=commit %H"];
        args.extend(limit.as_deref());
        args.extend([revs, "--", path]);
        let out = self.git.run(&args)?.into_stdout_string();
        let mut commits: Vec<(String, String)> = Vec::new();
        for line in out.lines().filter(|l| !l.is_empty()) {
            match line.strip_prefix("commit ") {
                Some(oid) => commits.push((oid.to_string(), path.to_string())),
                None => {
                    if let Some(last) = commits.last_mut() {
                        last.1 = line.to_string();
                    }
                }
            }
        }
        Ok(commits)
    }

    /// Whether `path` in the working tree or index differs from `HEAD`.
    fn path_changed(&self, path: &str) -> Result<bool> {
        let out = self.git.run(&["status", "--porcelain", "--", path])?;
        Ok(!out.stdout.is_empty())
    }

    /// Loads up to `limit` commits into a Vec.
    pub fn commits(&self, scope: &LogScope, limit: usize) -> Result<Vec<Commit>> {
        let mut commits = Vec::new();
        self.stream_commits(scope, limit, |c| {
            commits.push(c);
            true
        })?;
        Ok(commits)
    }
}

/// Whether `a` and `b` name the same directory, going by where they
/// really are when both exist (git prints `C:/x` where Rust has `C:\x`,
/// and a temp dir may be reached through a short or linked name).
pub fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => {
            let norm = |p: &Path| {
                let s = p.to_string_lossy().replace('\\', "/");
                let s = s.trim_end_matches('/').to_string();
                if cfg!(windows) { s.to_lowercase() } else { s }
            };
            norm(a) == norm(b)
        }
    }
}

/// `path` as reached from `base`: `.` for `base` itself, `.worktrees/x`
/// below it, `../..` above it. In full when they share no root (another
/// drive). Both are resolved first when they exist, as for [`same_path`].
pub fn relative_path(path: &Path, base: &Path) -> String {
    let (real_path, real_base) = match (std::fs::canonicalize(path), std::fs::canonicalize(base)) {
        (Ok(p), Ok(b)) => (p, b),
        _ => (path.to_path_buf(), base.to_path_buf()),
    };
    let to: Vec<_> = real_path.components().collect();
    let from: Vec<_> = real_base.components().collect();
    let same = |a: &std::path::Component, b: &std::path::Component| {
        if cfg!(windows) {
            a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
        } else {
            a == b
        }
    };
    let common = to.iter().zip(&from).take_while(|(a, b)| same(a, b)).count();
    if common == 0 {
        return path.display().to_string();
    }
    let parts: Vec<String> = std::iter::repeat_n("..".to_string(), from.len() - common)
        .chain(
            to[common..]
                .iter()
                .map(|c| c.as_os_str().to_string_lossy().into_owned()),
        )
        .collect();
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// Bytes taken by the files under `dir`, without following links and
/// leaving out the folders in `skip` (worktrees nested in it). Folders that
/// can't be read are left out too; only an unreadable `dir` is an error.
pub fn disk_usage(dir: &Path, skip: &[PathBuf]) -> std::io::Result<u64> {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    let mut first = true;
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if first => return Err(e),
            Err(_) => continue,
        };
        first = false;
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let path = entry.path();
            if meta.is_dir() {
                if !skip.contains(&path) {
                    pending.push(path);
                }
            } else {
                total += meta.len();
            }
        }
    }
    Ok(total)
}

/// What [`Repo::remote_config`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Remote names, as `git remote` lists them.
    pub remotes: Vec<String>,
    /// As [`Repo::base_branch_setting`] gives it.
    pub base_branch: Option<String>,
}

/// `base` and the local and remote branches of the same name.
fn same_branch<'a>(refs: &'a [GitRef], base: &'a GitRef) -> impl Iterator<Item = &'a GitRef> {
    let name = base.branch_name();
    refs.iter()
        .filter(move |r| r.symref.is_none() && r.branch_name() == name)
        .filter(|r| matches!(r.kind, RefKind::LocalBranch | RefKind::RemoteBranch { .. }))
}

/// A new empty directory under the system's temp directory, deleted with
/// everything in it when dropped.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tt-git-{}-{n}", std::process::id()));
        // One left by an earlier process with the same id.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)
            .map_err(|e| GitError::Refused(format!("can't make a scratch folder in {}: {e}", path.display())))?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!("removing {} failed: {e}", self.0.display());
        }
    }
}

/// Whether for-each-ref's `pattern` (with no glob characters) selects
/// `refname`: the same name, or one under it.
fn ref_pattern_matches(pattern: &str, refname: &str) -> bool {
    refname
        .strip_prefix(pattern)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || pattern.ends_with('/'))
}

/// How to draw `commits` with `merges` left out: see [`Drawn`]. `walked`
/// is every commit git listed, merges included, children before parents;
/// `trunk` the base branch's first-parent line ([`Repo::trunk`]).
///
/// A merge off the trunk that took a trunk commit in only kept a branch up
/// to date, so it stands for its first parent and draws nothing. Any other
/// merge brought a branch's work in: those commits are drawn in the line
/// they were merged into, as if they'd been made there, and the merge
/// stands for the tip of what it merged. That needs all of the work listed
/// above where it lands; when some is further down (a long-lived branch),
/// the branch keeps its own lane to where it forked and joins the line it
/// was merged into at the merge's place.
fn drawn_without_merges(
    commits: &[Commit],
    walked: &[(Oid, Parents)],
    merges: &HashSet<Oid>,
    trunk: &HashSet<Oid>,
) -> Drawn {
    let rows: HashMap<Oid, usize> = walked.iter().enumerate().map(|(i, (oid, _))| (*oid, i)).collect();
    // What each merge stands for, before following merges that stand for
    // merges.
    let mut instead: HashMap<Oid, Oid> = HashMap::new();
    fn resolve(instead: &HashMap<Oid, Oid>, mut oid: Oid) -> Oid {
        while let Some(next) = instead.get(&oid) {
            oid = *next;
        }
        oid
    }
    // The work each merge drawn inline brought in, and the line it landed in.
    let mut runs: HashMap<Oid, (HashSet<Oid>, Oid)> = HashMap::new();
    // Lines joined to a commit standing in for a merge.
    let mut joined: HashMap<Oid, Parents> = HashMap::new();
    let mut landed = HashSet::new();
    // Parents first, so what they stand for is settled.
    for (oid, parents) in walked.iter().rev().filter(|(oid, _)| merges.contains(oid)) {
        let first = parents[0];
        let merged = &parents[1..];
        let sync = !trunk.contains(oid) && merged.iter().any(|p| trunk.contains(p));
        let run = if sync {
            HashSet::new()
        } else {
            brought_in(walked, &rows, first, merged)
        };
        // The last parent's line is drawn on top, and it is the tip of the
        // work unless that parent was already in.
        let Some(tip) = merged.iter().rev().find(|p| run.contains(p)).copied() else {
            instead.insert(*oid, first);
            continue;
        };
        let into = resolve(&instead, first);
        let below = |o: &Oid| rows.get(o).copied().unwrap_or(usize::MAX);
        // The commits whose drawn lines leave the work: they go on in `into`,
        // so must be above it.
        let inline = run
            .iter()
            .filter(|c| !merges.contains(c))
            .filter(|c| walked[rows[*c]].1.iter().any(|p| !run.contains(&resolve(&instead, *p))))
            .all(|c| rows[c] < below(&into));
        if inline {
            instead.insert(*oid, tip);
            landed.insert(*oid);
            runs.insert(*oid, (run, into));
            continue;
        }
        // The higher of the two lines takes the merge's place and joins
        // the other.
        let tip = resolve(&instead, tip);
        let (stand, other) = if below(&tip) < below(&into) {
            (tip, into)
        } else {
            (into, tip)
        };
        instead.insert(*oid, stand);
        landed.insert(*oid);
        if rows.contains_key(&other) {
            joined.entry(stand).or_default().push(other);
        }
    }
    // The runs each commit brought in is in, smallest first: a branch
    // merged into a branch that was merged in turn.
    let mut within: HashMap<Oid, Vec<&(HashSet<Oid>, Oid)>> = HashMap::new();
    for run in runs.values() {
        for oid in &run.0 {
            within.entry(*oid).or_default().push(run);
        }
    }
    for list in within.values_mut() {
        list.sort_by_key(|(run, _)| run.len());
    }
    let mut parents = HashMap::new();
    for c in commits {
        let runs = within.get(&c.oid).map_or(&[][..], Vec::as_slice);
        let mut drawn = Parents::new();
        let own = c.parents.iter().map(|p| {
            let mut p = resolve(&instead, *p);
            for (run, into) in runs {
                // Leaving the work brought in: go on in the line it landed in.
                if !run.contains(&p) {
                    p = *into;
                }
            }
            p
        });
        for p in own.chain(joined.get(&c.oid).into_iter().flatten().copied()) {
            let p = resolve(&instead, p);
            if p != c.oid && !drawn.contains(&p) {
                drawn.push(p);
            }
        }
        if drawn != c.parents {
            parents.insert(c.oid, drawn);
        }
    }
    let listed: HashSet<Oid> = commits.iter().map(|c| c.oid).collect();
    let stand_ins: HashMap<Oid, Oid> = merges
        .iter()
        .map(|m| (*m, resolve(&instead, *m)))
        .filter(|(_, o)| listed.contains(o))
        .collect();
    let landed = landed.iter().filter_map(|m| stand_ins.get(m).copied()).collect();
    Drawn {
        parents,
        stand_ins,
        landed,
    }
}

/// The commits `merged` reach that `first` doesn't, among `walked`: what
/// a merge of them into `first` brought in. Walks down from the merge's
/// parents in list order, which has every child before its parents, and
/// stops once nothing left to visit is reached from `merged` alone.
fn brought_in(walked: &[(Oid, Parents)], rows: &HashMap<Oid, usize>, first: Oid, merged: &[Oid]) -> HashSet<Oid> {
    let mut walk = Walk::default();
    if let Some(&row) = rows.get(&first) {
        walk.reach(row, Walk::FIRST);
    }
    for p in merged {
        if let Some(&row) = rows.get(p) {
            walk.reach(row, Walk::MERGED);
        }
    }
    let mut run = HashSet::new();
    while walk.only_merged > 0 {
        let Some(std::cmp::Reverse(row)) = walk.queue.pop() else {
            break;
        };
        // Every child is above, so the flags are final.
        let flag = walk.flags[&row];
        if flag == Walk::MERGED {
            walk.only_merged -= 1;
            run.insert(walked[row].0);
        }
        for p in &walked[row].1 {
            if let Some(&prow) = rows.get(p) {
                walk.reach(prow, flag);
            }
        }
    }
    run
}

/// [`brought_in`]'s walk: which side reaches each row, and the rows left.
#[derive(Default)]
struct Walk {
    flags: HashMap<usize, u8>,
    queue: std::collections::BinaryHeap<std::cmp::Reverse<usize>>,
    /// Rows queued that only the merged side reaches.
    only_merged: usize,
}

impl Walk {
    const MERGED: u8 = 1;
    const FIRST: u8 = 2;

    fn reach(&mut self, row: usize, flag: u8) {
        let before = self.flags.get(&row).copied();
        let after = before.unwrap_or(0) | flag;
        if before == Some(after) {
            return;
        }
        self.flags.insert(row, after);
        match before {
            None => {
                self.queue.push(std::cmp::Reverse(row));
                if after == Self::MERGED {
                    self.only_merged += 1;
                }
            }
            Some(Self::MERGED) => self.only_merged -= 1,
            Some(_) => {}
        }
    }
}

/// `git log` in `order` with [`parse::LOG_FORMAT`], up to `limit`.
fn log_args(order: LogOrder, limit: usize) -> Vec<String> {
    vec![
        "log".into(),
        order.flag().into(),
        "-z".into(),
        parse::LOG_FORMAT.into(),
        format!("--max-count={limit}"),
    ]
}

/// Appends `dir/rel` to a [`Repo::ref_fingerprint`]: its path and length
/// before its content, so no two different sets of files run together the
/// same, or a mark that it's missing.
fn fingerprint_file(out: &mut Vec<u8>, dir: &Path, rel: &Path) -> std::io::Result<()> {
    out.extend_from_slice(rel.as_os_str().as_encoded_bytes());
    out.push(0);
    match std::fs::read(dir.join(rel)) {
        Ok(content) => {
            out.push(b'+');
            out.extend_from_slice(&(content.len() as u64).to_le_bytes());
            out.extend_from_slice(&content);
        }
        // Not there (or deleted while listed): an absent ref.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => out.push(b'-'),
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Appends every file under `dir/rel` to a [`Repo::ref_fingerprint`], in
/// name order, leaving out `.lock` files (updates not yet made).
fn fingerprint_tree(out: &mut Vec<u8>, dir: &Path, rel: &Path) -> std::io::Result<()> {
    for entry in sorted_entries(&dir.join(rel))? {
        let rel = rel.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fingerprint_tree(out, dir, &rel)?;
        } else if !entry.file_name().as_encoded_bytes().ends_with(b".lock") {
            fingerprint_file(out, dir, &rel)?;
        }
    }
    Ok(())
}

/// `dir`'s entries by name; none if it doesn't exist.
/// When the worktree at `path` was made: the creation time of the `.git`
/// file git writes into it, or its modification time where the filesystem
/// keeps no creation time. `None` when it's gone, which sorts it last.
fn worktree_created(path: &Path) -> Option<std::time::SystemTime> {
    let meta = std::fs::metadata(path.join(".git")).ok()?;
    meta.created().or_else(|_| meta.modified()).ok()
}

fn sorted_entries(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}
