//! Pure scheduling: which waiting tasks may start now. No I/O; the caller
//! builds the inputs from the store and calls `select` inside its atomic claim.

use crate::ids::{ProfileId, TaskId};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: TaskId,
    pub agents: Vec<ProfileId>,
    pub depends_on: Vec<TaskId>,
    pub scope: Vec<String>,
    pub allow_overlap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRun {
    pub task: TaskId,
    pub profile: ProfileId,
    pub scope: Vec<String>,
    pub allow_overlap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_parallel: u32,
    /// A profile absent from the map allows 1 concurrent run.
    pub max_concurrent: BTreeMap<ProfileId, u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    Dependency(TaskId),
    Capacity,
    ProfileBusy(ProfileId),
    ProfileUnusable(ProfileId),
    ScopeOverlap(TaskId),
}

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Wait::Dependency(t) => write!(f, "waiting for {t} to merge"),
            Wait::Capacity => f.write_str("max_parallel reached"),
            Wait::ProfileBusy(p) => write!(f, "profile {p} busy"),
            Wait::ProfileUnusable(p) => write!(f, "profile {p} unusable"),
            Wait::ScopeOverlap(t) => write!(f, "scope overlaps {t}"),
        }
    }
}

/// Path components of a scope entry; `None` means the whole repo.
fn components(entry: &str) -> Option<Vec<&str>> {
    let mut e = entry;
    while let Some(rest) = e.strip_prefix("./") {
        e = rest;
    }
    let e = e.trim_end_matches('/');
    if e.is_empty() || e == "." {
        return None;
    }
    Some(e.split('/').filter(|c| !c.is_empty()).collect())
}

fn entries_overlap(a: &str, b: &str) -> bool {
    match (components(a), components(b)) {
        (Some(x), Some(y)) => {
            let n = x.len().min(y.len());
            x[..n] == y[..n]
        }
        _ => true,
    }
}

/// An empty scope means the whole repo. Entries overlap when one path's
/// components are a prefix of the other's (`src/export` vs `src/exporter`: no).
pub fn scopes_overlap(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a.iter().any(|x| b.iter().any(|y| entries_overlap(x, y)))
}

/// FIFO selection. Candidates are in task-seq order. A `Capacity` wait blocks
/// every later candidate; other waits do not. Tasks selected in this pass
/// count as running for the candidates after them.
pub fn select(
    cands: &[Candidate],
    merged: &BTreeSet<TaskId>,
    active: &[ActiveRun],
    usable: &BTreeSet<ProfileId>,
    limits: &Limits,
) -> (Vec<TaskId>, Vec<(TaskId, Wait)>) {
    let mut started: Vec<TaskId> = Vec::new();
    let mut waits: Vec<(TaskId, Wait)> = Vec::new();
    let mut selected: Vec<&Candidate> = Vec::new();
    let mut selected_runs = 0usize;
    let mut capacity_blocked = false;

    for c in cands {
        if c.agents.is_empty() {
            continue;
        }
        if capacity_blocked {
            waits.push((c.id.clone(), Wait::Capacity));
            continue;
        }
        match check(c, merged, active, usable, limits, &selected, selected_runs) {
            None => {
                selected_runs += c.agents.len();
                started.push(c.id.clone());
                selected.push(c);
            }
            Some(w) => {
                capacity_blocked = w == Wait::Capacity;
                waits.push((c.id.clone(), w));
            }
        }
    }
    (started, waits)
}

fn check(
    c: &Candidate,
    merged: &BTreeSet<TaskId>,
    active: &[ActiveRun],
    usable: &BTreeSet<ProfileId>,
    limits: &Limits,
    selected: &[&Candidate],
    selected_runs: usize,
) -> Option<Wait> {
    if let Some(dep) = c.depends_on.iter().find(|d| !merged.contains(*d)) {
        return Some(Wait::Dependency(dep.clone()));
    }
    if let Some(p) = c.agents.iter().find(|p| !usable.contains(*p)) {
        return Some(Wait::ProfileUnusable(p.clone()));
    }
    if active.len() + selected_runs + c.agents.len() > limits.max_parallel as usize {
        return Some(Wait::Capacity);
    }
    for (i, p) in c.agents.iter().enumerate() {
        let running = active.iter().filter(|r| &r.profile == p).count()
            + selected
                .iter()
                .map(|s| s.agents.iter().filter(|a| *a == p).count())
                .sum::<usize>();
        // Earlier duplicates of this profile in the same candidate count too.
        let own = c.agents[..=i].iter().filter(|a| *a == p).count();
        let max = limits.max_concurrent.get(p).copied().unwrap_or(1) as usize;
        if running + own > max {
            return Some(Wait::ProfileBusy(p.clone()));
        }
    }
    if !c.allow_overlap {
        let conflict = active
            .iter()
            .filter(|r| r.task != c.id && !r.allow_overlap)
            .find(|r| scopes_overlap(&c.scope, &r.scope))
            .map(|r| r.task.clone())
            .or_else(|| {
                selected
                    .iter()
                    .filter(|s| !s.allow_overlap)
                    .find(|s| scopes_overlap(&c.scope, &s.scope))
                    .map(|s| s.id.clone())
            });
        if let Some(t) = conflict {
            return Some(Wait::ScopeOverlap(t));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: u64) -> TaskId {
        TaskId::from_seq(n)
    }
    fn p(s: &str) -> ProfileId {
        ProfileId::parse(s).unwrap()
    }
    fn sc(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn cand(n: u64, agents: &[&str], scope: &[&str]) -> Candidate {
        Candidate {
            id: t(n),
            agents: agents.iter().map(|a| p(a)).collect(),
            depends_on: vec![],
            scope: sc(scope),
            allow_overlap: false,
        }
    }
    fn active(n: u64, profile: &str, scope: &[&str]) -> ActiveRun {
        ActiveRun {
            task: t(n),
            profile: p(profile),
            scope: sc(scope),
            allow_overlap: false,
        }
    }
    fn usable(ps: &[&str]) -> BTreeSet<ProfileId> {
        ps.iter().map(|s| p(s)).collect()
    }
    fn limits(max_parallel: u32) -> Limits {
        Limits {
            max_parallel,
            max_concurrent: [(p("a"), 10), (p("b"), 10)].into(),
        }
    }

    #[test]
    fn scope_rules() {
        assert!(scopes_overlap(
            &sc(&["src/export"]),
            &sc(&["src/export/csv.rs"])
        ));
        assert!(scopes_overlap(
            &sc(&["src/export/csv.rs"]),
            &sc(&["src/export"])
        ));
        assert!(!scopes_overlap(
            &sc(&["src/export"]),
            &sc(&["src/exporter"])
        ));
        assert!(scopes_overlap(&[], &sc(&["x"])));
        assert!(scopes_overlap(&sc(&["x"]), &[]));
        assert!(scopes_overlap(&[], &[]));
        assert!(scopes_overlap(&sc(&["./a/"]), &sc(&["a"])));
        assert!(scopes_overlap(&sc(&["./"]), &sc(&["a"])));
        assert!(!scopes_overlap(&sc(&["a", "b"]), &sc(&["c", "d/e"])));
        assert!(scopes_overlap(&sc(&["a", "b"]), &sc(&["c", "b/e"])));
    }

    #[test]
    fn dependency_waits_until_merged() {
        let mut c = cand(2, &["a"], &["x"]);
        c.depends_on = vec![t(1)];
        let u = usable(&["a"]);
        let (start, waits) = select(&[c.clone()], &BTreeSet::new(), &[], &u, &limits(4));
        assert!(start.is_empty());
        assert_eq!(waits, vec![(t(2), Wait::Dependency(t(1)))]);
        let merged: BTreeSet<_> = [t(1)].into();
        let (start, waits) = select(&[c], &merged, &[], &u, &limits(4));
        assert_eq!(start, vec![t(2)]);
        assert!(waits.is_empty());
    }

    #[test]
    fn fifo_capacity_blocks_later() {
        let cands = [cand(1, &["a", "b"], &["x"]), cand(2, &["a"], &["y"])];
        let act = [active(9, "a", &["z"])];
        let (start, waits) = select(
            &cands,
            &BTreeSet::new(),
            &act,
            &usable(&["a", "b"]),
            &limits(2),
        );
        assert!(start.is_empty());
        assert_eq!(waits, vec![(t(1), Wait::Capacity), (t(2), Wait::Capacity)]);
    }

    #[test]
    fn capacity_counts_all_agents_and_selected() {
        let cands = [
            cand(1, &["a", "b"], &["x"]),
            cand(2, &["a"], &["y"]),
            cand(3, &["a"], &["z"]),
        ];
        let (start, waits) = select(
            &cands,
            &BTreeSet::new(),
            &[],
            &usable(&["a", "b"]),
            &limits(3),
        );
        assert_eq!(start, vec![t(1), t(2)]);
        assert_eq!(waits, vec![(t(3), Wait::Capacity)]);
    }

    #[test]
    fn scope_wait_does_not_block_later() {
        let cands = [cand(1, &["a"], &["src"]), cand(2, &["a"], &["docs"])];
        let act = [active(9, "b", &["src/lib.rs"])];
        let (start, waits) = select(
            &cands,
            &BTreeSet::new(),
            &act,
            &usable(&["a", "b"]),
            &limits(4),
        );
        assert_eq!(start, vec![t(2)]);
        assert_eq!(waits, vec![(t(1), Wait::ScopeOverlap(t(9)))]);
    }

    #[test]
    fn selected_tasks_count_for_later() {
        let cands = [cand(1, &["a"], &["src"]), cand(2, &["b"], &["src/x"])];
        let (start, waits) = select(
            &cands,
            &BTreeSet::new(),
            &[],
            &usable(&["a", "b"]),
            &limits(4),
        );
        assert_eq!(start, vec![t(1)]);
        assert_eq!(waits, vec![(t(2), Wait::ScopeOverlap(t(1)))]);
    }

    #[test]
    fn allow_overlap_skips_scope() {
        let mut c = cand(1, &["a"], &["src"]);
        c.allow_overlap = true;
        let act = [active(9, "b", &["src"])];
        let (start, _) = select(&[c], &BTreeSet::new(), &act, &usable(&["a"]), &limits(4));
        assert_eq!(start, vec![t(1)]);

        // Either side's flag is enough.
        let mut run = active(9, "b", &["src"]);
        run.allow_overlap = true;
        let (start, _) = select(
            &[cand(1, &["a"], &["src"])],
            &BTreeSet::new(),
            &[run],
            &usable(&["a"]),
            &limits(4),
        );
        assert_eq!(start, vec![t(1)]);

        // And against a task selected earlier in the same pass.
        let mut first = cand(1, &["a"], &["src"]);
        first.allow_overlap = true;
        let (start, _) = select(
            &[first, cand(2, &["b"], &["src"])],
            &BTreeSet::new(),
            &[],
            &usable(&["a", "b"]),
            &limits(4),
        );
        assert_eq!(start, vec![t(1), t(2)]);
    }

    #[test]
    fn unusable_profile_waits() {
        let cands = [cand(1, &["a", "b"], &["x"]), cand(2, &["a"], &["y"])];
        let (start, waits) = select(&cands, &BTreeSet::new(), &[], &usable(&["a"]), &limits(4));
        assert_eq!(start, vec![t(2)]);
        assert_eq!(waits, vec![(t(1), Wait::ProfileUnusable(p("b")))]);
    }

    #[test]
    fn profile_busy_counts_active_selected_and_duplicates() {
        let mut l = limits(10);
        l.max_concurrent.insert(p("a"), 1);
        // Default of 1 for absent profile.
        l.max_concurrent.remove(&p("b"));
        let cands = [
            cand(1, &["a"], &["x"]),
            cand(2, &["a"], &["y"]),
            cand(3, &["b"], &["z"]),
            cand(4, &["b", "b"], &["w"]),
        ];
        let act = [active(9, "b", &["q"])];
        let (start, waits) = select(&cands, &BTreeSet::new(), &act, &usable(&["a", "b"]), &l);
        assert_eq!(start, vec![t(1)]);
        assert_eq!(
            waits,
            vec![
                (t(2), Wait::ProfileBusy(p("a"))),
                (t(3), Wait::ProfileBusy(p("b"))),
                (t(4), Wait::ProfileBusy(p("b"))),
            ]
        );
    }

    #[test]
    fn same_task_runs_never_conflict_and_empty_agents_skipped() {
        let c = cand(1, &["a"], &["src"]);
        let act = [active(1, "b", &["src"])];
        let (start, _) = select(
            &[c, cand(2, &[], &["x"])],
            &BTreeSet::new(),
            &act,
            &usable(&["a"]),
            &limits(4),
        );
        assert_eq!(start, vec![t(1)]);
    }

    #[test]
    fn wait_display() {
        assert_eq!(
            Wait::Dependency(t(3)).to_string(),
            "waiting for task-3 to merge"
        );
        assert_eq!(Wait::Capacity.to_string(), "max_parallel reached");
        assert_eq!(Wait::ProfileBusy(p("a")).to_string(), "profile a busy");
        assert_eq!(
            Wait::ProfileUnusable(p("a")).to_string(),
            "profile a unusable"
        );
        assert_eq!(
            Wait::ScopeOverlap(t(2)).to_string(),
            "scope overlaps task-2"
        );
    }
}
