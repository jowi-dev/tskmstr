//! Stacked pull requests for `tm merge` (GitHub issue #273).
//!
//! A stacked PR is opened against another open PR's head branch instead of
//! the default branch, so it can build on code that has not landed yet. Its
//! parent PR can have a parent of its own: C on B on A on main.
//!
//! GitHub reports a PR's base branch exactly as it was opened. When the
//! parent merges, its branch is usually not deleted, so GitHub never moves
//! the child's base to main. Merging the child then lands it on a branch
//! nothing reads, and its code never reaches main. This module works out
//! where each PR should really land:
//!
//! - [`StackLookup::effective_base`] follows a base branch past every
//!   parent PR that already merged, to the branch that parent merged into.
//! - [`StackLookup::chain`] lists a PR's open parent PRs, nearest last.
//! - [`plan`] orders a set of tickets so parents merge before children, and
//!   names the branch each PR will land on.
//!
//! Everything here is pure over `gh`'s PR lists, so the board and the CLI
//! share one answer.

use std::collections::HashSet;
use std::path::Path;

use crate::github::gh_cli::{PrLifecycle, PrSummary};
use crate::github::pr::{PrInfo, find_issue_key};

/// One PR in a stack, as [`StackLookup::chain`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackPr {
    /// The PR number.
    pub number: u64,
    /// The PR's ticket key, or `None` when the PR names no ticket. `tm
    /// merge` works by ticket key, so it cannot merge a keyless parent.
    pub key: Option<String>,
    /// The PR's head branch.
    pub branch: String,
    /// The PR's base branch, as GitHub reports it.
    pub base: String,
    /// The branch the PR would land on if it merged now:
    /// [`StackLookup::effective_base`] of `base`.
    pub target: String,
}

/// A PR and its open parent PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackChain {
    /// The PR itself.
    pub pr: StackPr,
    /// Its open parent PRs, the root of the stack first and the nearest
    /// parent last. Empty when the PR lands on a branch no open PR owns.
    pub ancestors: Vec<StackPr>,
}

impl StackChain {
    /// The parents `tm merge` can merge along with this PR, root first:
    /// the nearest parents up to, but not including, the first one with no
    /// ticket key. A keyless parent stops the walk, because merging an
    /// ancestor above it would still leave this PR on the keyless parent's
    /// branch.
    pub fn mergeable_ancestors(&self) -> &[StackPr] {
        let keyless = self.ancestors.iter().rposition(|pr| pr.key.is_none());
        match keyless {
            Some(index) => &self.ancestors[index + 1..],
            None => &self.ancestors,
        }
    }
}

/// The PR lists a stack is worked out from.
pub struct StackLookup<'a> {
    /// The repo's open PRs (`gh pr list`).
    pub open: &'a [PrInfo],
    /// The repo's PRs in every state (`gh pr list --state all`), for the
    /// merged parents.
    pub all: &'a [PrSummary],
    /// Branches that are never treated as a merged parent's leftover
    /// branch, even when some merged PR came from them: the repo's default
    /// branch and every lane's `base_branch` (see [`terminal_branches`]).
    /// A release PR from `main` into `production` would otherwise send
    /// every PR into `main` on to `production`.
    pub terminals: &'a [String],
    /// Accepts the ticket keys this backend owns, for
    /// [`find_issue_key`].
    pub accept: &'a dyn Fn(&str) -> bool,
}

impl StackLookup<'_> {
    /// The branch a PR based on `base` would really land on.
    ///
    /// Returns `base` unchanged when it is a terminal branch, an open PR's
    /// head branch, or no PR's head branch at all. When `base` is the head
    /// branch of a PR that already merged, follows that PR's own base and
    /// repeats, so a chain of merged parents leads to the branch the
    /// bottom one merged into. Of several merged PRs from the same branch,
    /// the most recently updated one counts.
    pub fn effective_base(&self, base: &str) -> String {
        let mut current = base.to_string();
        let mut seen = HashSet::new();
        while seen.insert(current.clone()) {
            if self.terminals.iter().any(|branch| *branch == current)
                || self.open.iter().any(|pr| pr.head_ref_name == current)
            {
                break;
            }
            match self.merged_owner(&current) {
                Some(parent) => current = parent.base_ref_name.clone(),
                None => break,
            }
        }
        current
    }

    /// The merged PR whose head branch is `branch`, the most recently
    /// updated one when there are several, or `None` when no merged PR
    /// came from it. Only PRs whose base GitHub reported count.
    pub fn merged_owner(&self, branch: &str) -> Option<&PrSummary> {
        self.all
            .iter()
            .filter(|pr| {
                pr.lifecycle == PrLifecycle::Merged
                    && pr.head_ref_name == branch
                    && !pr.base_ref_name.is_empty()
            })
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
    }

    /// `pr` and its open parent PRs. A parent is the open PR whose head
    /// branch is the child's [`effective_base`](Self::effective_base); the
    /// walk repeats from each parent until the base belongs to no open PR.
    pub fn chain(&self, pr: &PrInfo) -> StackChain {
        let link = self.link(pr);
        let mut seen = HashSet::from([pr.number]);
        let mut ancestors = Vec::new();
        let mut target = link.target.clone();
        while let Some(parent) = self
            .open
            .iter()
            .find(|open| open.head_ref_name == target && !seen.contains(&open.number))
        {
            seen.insert(parent.number);
            let parent_link = self.link(parent);
            target = parent_link.target.clone();
            ancestors.push(parent_link);
        }
        ancestors.reverse();
        StackChain {
            pr: link,
            ancestors,
        }
    }

    fn link(&self, pr: &PrInfo) -> StackPr {
        StackPr {
            number: pr.number,
            key: find_issue_key(pr, self.accept),
            branch: pr.head_ref_name.clone(),
            base: pr.base_ref_name.clone(),
            target: self.effective_base(&pr.base_ref_name),
        }
    }
}

/// The terminal branches for a repo (see [`StackLookup::terminals`]):
/// every lane's configured `base_branch`, plus `repo_root`'s default
/// branch from `origin/HEAD` when git knows it.
pub fn terminal_branches<'a>(
    lane_bases: impl IntoIterator<Item = &'a str>,
    repo_root: &Path,
) -> Vec<String> {
    let mut branches: Vec<String> = lane_bases.into_iter().map(str::to_string).collect();
    if let Some(default) = crate::cli::init::detect_origin_default_branch(repo_root) {
        branches.push(default);
    }
    branches
}

/// One ticket's place in a merge [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    /// The ticket key `tm merge` merges.
    pub key: String,
    /// The ticket's open PR, or `None` when none was found. `tm merge`
    /// reports that ticket's error when its turn comes.
    pub number: Option<u64>,
    /// The branch the PR will land on once every earlier step merged, or
    /// `None` without a PR.
    pub target: Option<String>,
    /// The PR's base as GitHub reports it now, when `tm merge` will switch
    /// it to `target` first.
    pub retarget_from: Option<String>,
    /// Whether the step is a parent added to the operator's request,
    /// rather than a ticket they named.
    pub added_parent: bool,
    /// The keys of this PR's parents that merge earlier in the same plan.
    /// A batch merges this ticket only after all of them merged.
    pub after: Vec<String>,
}

/// Orders `requested` (ticket keys paired with their PR's chain, or `None`
/// without a PR) so every parent merges before its children, and names
/// each PR's landing branch.
///
/// Tickets keep their requested order except that a ticket's in-plan
/// parents move ahead of it, root first. With `include_parents`, each
/// ticket's [`StackChain::mergeable_ancestors`] join the plan too, marked
/// [`PlanStep::added_parent`].
///
/// A step's `target` is its nearest parent's `target` when that parent is
/// in the plan, because the parent lands first and leaves its branch dead.
/// Otherwise it is the chain's own target: the open parent's branch, or
/// where a merged parent's branch leads.
pub fn plan(requested: &[(String, Option<StackChain>)], include_parents: bool) -> Vec<PlanStep> {
    let requested_keys: HashSet<&str> = requested.iter().map(|(key, _)| key.as_str()).collect();
    let mut steps: Vec<PlanStep> = Vec::new();

    for (key, chain) in requested {
        let Some(chain) = chain else {
            if !steps.iter().any(|step| step.key == *key) {
                steps.push(PlanStep {
                    key: key.clone(),
                    number: None,
                    target: None,
                    retarget_from: None,
                    added_parent: false,
                    after: Vec::new(),
                });
            }
            continue;
        };
        let mergeable = chain.mergeable_ancestors();
        let in_plan = |pr: &StackPr| match &pr.key {
            Some(parent_key) => {
                requested_keys.contains(parent_key.as_str())
                    || (include_parents && mergeable.contains(pr))
            }
            None => false,
        };
        let mut parent_target: Option<String> = None;
        let mut after: Vec<String> = Vec::new();
        for (index, pr) in chain
            .ancestors
            .iter()
            .chain(std::iter::once(&chain.pr))
            .enumerate()
        {
            let is_self = index == chain.ancestors.len();
            let pr_key = if is_self {
                key.clone()
            } else if in_plan(pr) {
                pr.key.clone().unwrap_or_default()
            } else {
                // A parent outside the plan resets the landing branch: the
                // PRs above it land on its branch, not on anything below.
                parent_target = None;
                after.clear();
                continue;
            };
            let target = parent_target.clone().unwrap_or_else(|| pr.target.clone());
            if !steps.iter().any(|step| step.key == pr_key) {
                steps.push(PlanStep {
                    key: pr_key.clone(),
                    number: Some(pr.number),
                    retarget_from: (target != pr.base).then(|| pr.base.clone()),
                    target: Some(target.clone()),
                    added_parent: !requested_keys.contains(pr_key.as_str()),
                    after: after.clone(),
                });
            }
            parent_target = Some(target);
            after.push(pr_key);
        }
    }
    steps
}

/// The parents `tm merge` could add to `requested`: each ticket's
/// [`StackChain::mergeable_ancestors`] not already requested, root first
/// and without repeats.
pub fn offered_parents(requested: &[(String, Option<StackChain>)]) -> Vec<StackPr> {
    let requested_keys: HashSet<&str> = requested.iter().map(|(key, _)| key.as_str()).collect();
    let mut offered: Vec<StackPr> = Vec::new();
    for chain in requested.iter().filter_map(|(_, chain)| chain.as_ref()) {
        for pr in chain.mergeable_ancestors() {
            let key = pr.key.as_deref().unwrap_or_default();
            if !requested_keys.contains(key) && !offered.iter().any(|seen| seen.number == pr.number)
            {
                offered.push(pr.clone());
            }
        }
    }
    offered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(number: u64, key: &str, branch: &str, base: &str) -> PrInfo {
        PrInfo {
            number,
            url: String::new(),
            title: format!("{key}: change"),
            body: String::new(),
            head_ref_name: branch.to_string(),
            base_ref_name: base.to_string(),
        }
    }

    fn merged(number: u64, branch: &str, base: &str, updated_at: &str) -> PrSummary {
        PrSummary {
            number,
            head_ref_name: branch.to_string(),
            head_ref_oid: String::new(),
            base_ref_name: base.to_string(),
            lifecycle: PrLifecycle::Merged,
            updated_at: updated_at.to_string(),
        }
    }

    fn accept(token: &str) -> bool {
        token.starts_with("GH-")
    }

    fn lookup<'a>(
        open: &'a [PrInfo],
        all: &'a [PrSummary],
        terminals: &'a [String],
    ) -> StackLookup<'a> {
        StackLookup {
            open,
            all,
            terminals,
            accept: &accept,
        }
    }

    #[test]
    fn a_base_no_pr_owns_is_its_own_effective_base() {
        let stack = lookup(&[], &[], &[]);
        assert_eq!(stack.effective_base("main"), "main");
    }

    #[test]
    fn a_merged_parents_branch_leads_to_where_the_parent_merged() {
        let all = [merged(1, "gh-1", "main", "2026-01-01")];
        let stack = lookup(&[], &all, &[]);
        assert_eq!(stack.effective_base("gh-1"), "main");
    }

    #[test]
    fn a_chain_of_merged_parents_leads_to_the_bottom_ones_base() {
        let all = [
            merged(2, "gh-2", "gh-1", "2026-01-02"),
            merged(1, "gh-1", "main", "2026-01-01"),
        ];
        let stack = lookup(&[], &all, &[]);
        assert_eq!(stack.effective_base("gh-2"), "main");
    }

    #[test]
    fn a_merged_parent_on_an_open_grandparent_leads_to_the_grandparent() {
        let open_prs = [open(1, "GH-1", "gh-1", "main")];
        let all = [merged(2, "gh-2", "gh-1", "2026-01-02")];
        let stack = lookup(&open_prs, &all, &[]);
        assert_eq!(stack.effective_base("gh-2"), "gh-1");
    }

    #[test]
    fn an_open_pr_from_the_branch_outranks_an_older_merged_one() {
        let open_prs = [open(3, "GH-3", "gh-1", "main")];
        let all = [merged(1, "gh-1", "main", "2026-01-01")];
        let stack = lookup(&open_prs, &all, &[]);
        assert_eq!(stack.effective_base("gh-1"), "gh-1");
    }

    #[test]
    fn a_terminal_branch_is_never_followed() {
        let all = [merged(9, "main", "production", "2026-01-01")];
        let terminals = ["main".to_string()];
        let stack = lookup(&[], &all, &terminals);
        assert_eq!(stack.effective_base("main"), "main");
    }

    #[test]
    fn the_most_recently_updated_merged_pr_from_a_branch_wins() {
        let all = [
            merged(1, "gh-1", "old-base", "2026-01-01"),
            merged(2, "gh-1", "main", "2026-02-01"),
        ];
        let stack = lookup(&[], &all, &[]);
        assert_eq!(stack.effective_base("gh-1"), "main");
    }

    #[test]
    fn a_merge_cycle_stops_instead_of_looping() {
        let all = [
            merged(1, "a", "b", "2026-01-01"),
            merged(2, "b", "a", "2026-01-01"),
        ];
        let stack = lookup(&[], &all, &[]);
        let base = stack.effective_base("a");
        assert!(base == "a" || base == "b");
    }

    fn three_level_stack() -> Vec<PrInfo> {
        vec![
            open(1, "GH-1", "gh-1", "main"),
            open(2, "GH-2", "gh-2", "gh-1"),
            open(3, "GH-3", "gh-3", "gh-2"),
        ]
    }

    #[test]
    fn chain_lists_open_parents_root_first() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let chain = stack.chain(&open_prs[2]);
        assert_eq!(chain.pr.key.as_deref(), Some("GH-3"));
        let parents: Vec<u64> = chain.ancestors.iter().map(|pr| pr.number).collect();
        assert_eq!(parents, [1, 2]);
        assert_eq!(chain.ancestors[0].target, "main");
    }

    #[test]
    fn chain_skips_a_merged_middle_parent() {
        let open_prs = [
            open(1, "GH-1", "gh-1", "main"),
            open(3, "GH-3", "gh-3", "gh-2"),
        ];
        let all = [merged(2, "gh-2", "gh-1", "2026-01-02")];
        let stack = lookup(&open_prs, &all, &[]);
        let chain = stack.chain(&open_prs[1]);
        assert_eq!(chain.pr.target, "gh-1");
        let parents: Vec<u64> = chain.ancestors.iter().map(|pr| pr.number).collect();
        assert_eq!(parents, [1]);
    }

    #[test]
    fn mergeable_ancestors_stop_below_a_keyless_parent() {
        let mut open_prs = three_level_stack();
        open_prs[1].title = "no ticket here".to_string();
        open_prs[1].head_ref_name = "feature".to_string();
        open_prs[2].base_ref_name = "feature".to_string();
        let stack = lookup(&open_prs, &[], &[]);
        let chain = stack.chain(&open_prs[2]);
        assert_eq!(chain.ancestors.len(), 2);
        assert!(chain.mergeable_ancestors().is_empty());
    }

    fn requested(stack: &StackLookup<'_>, prs: &[&PrInfo]) -> Vec<(String, Option<StackChain>)> {
        prs.iter()
            .map(|pr| {
                let chain = stack.chain(pr);
                (chain.pr.key.clone().unwrap(), Some(chain))
            })
            .collect()
    }

    fn order(steps: &[PlanStep]) -> Vec<(&str, &str)> {
        steps
            .iter()
            .map(|step| (step.key.as_str(), step.target.as_deref().unwrap_or("")))
            .collect()
    }

    #[test]
    fn plan_with_parents_merges_the_whole_stack_into_main() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let steps = plan(&requested(&stack, &[&open_prs[2]]), true);
        assert_eq!(
            order(&steps),
            [("GH-1", "main"), ("GH-2", "main"), ("GH-3", "main")]
        );
        assert!(steps[0].added_parent && steps[1].added_parent);
        assert!(!steps[2].added_parent);
        assert_eq!(steps[2].retarget_from.as_deref(), Some("gh-2"));
        assert_eq!(steps[2].after, ["GH-1", "GH-2"]);
    }

    #[test]
    fn plan_without_parents_lands_on_the_parent_branch() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let steps = plan(&requested(&stack, &[&open_prs[2]]), false);
        assert_eq!(order(&steps), [("GH-3", "gh-2")]);
        assert_eq!(steps[0].retarget_from, None);
        assert!(steps[0].after.is_empty());
    }

    #[test]
    fn plan_moves_a_requested_parent_ahead_of_its_child() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let steps = plan(&requested(&stack, &[&open_prs[2], &open_prs[1]]), false);
        assert_eq!(order(&steps), [("GH-2", "gh-1"), ("GH-3", "gh-1")]);
        assert_eq!(steps[1].after, ["GH-2"]);
        assert!(steps.iter().all(|step| !step.added_parent));
    }

    #[test]
    fn plan_switches_a_dead_parent_base_without_asking() {
        let open_prs = [open(3, "GH-3", "gh-3", "gh-2")];
        let all = [merged(2, "gh-2", "main", "2026-01-02")];
        let stack = lookup(&open_prs, &all, &[]);
        let steps = plan(&requested(&stack, &[&open_prs[0]]), false);
        assert_eq!(order(&steps), [("GH-3", "main")]);
        assert_eq!(steps[0].retarget_from.as_deref(), Some("gh-2"));
    }

    #[test]
    fn plan_keeps_a_ticket_without_a_pr_in_place() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let mut req = requested(&stack, &[&open_prs[0]]);
        req.insert(0, ("GH-9".to_string(), None));
        let steps = plan(&req, false);
        assert_eq!(order(&steps), [("GH-9", ""), ("GH-1", "main")]);
        assert_eq!(steps[0].number, None);
    }

    #[test]
    fn offered_parents_lists_unrequested_parents_once() {
        let open_prs = three_level_stack();
        let stack = lookup(&open_prs, &[], &[]);
        let req = requested(&stack, &[&open_prs[2], &open_prs[1]]);
        let offered: Vec<u64> = offered_parents(&req).iter().map(|pr| pr.number).collect();
        assert_eq!(offered, [1]);
    }
}
