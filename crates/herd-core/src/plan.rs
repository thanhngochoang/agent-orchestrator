//! Plan files: the TOML a planner writes (one `[[task]]` table per task),
//! parsed and validated here. Pure code, no I/O.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Deserialize;

use crate::config::HerdConfig;
use crate::ids::ProfileId;

pub const SKELETON_HEADER: &str =
    "# Write the plan here: one [[task]] table per task, then run `herd plan approve`.\n";

/// A skeleton plan file with the reason no usable plan was produced.
pub fn skeleton(reason: &str) -> String {
    format!("{SKELETON_HEADER}# The planner did not produce a usable plan: {reason}\n")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanFile {
    #[serde(default, rename = "task")]
    pub tasks: Vec<PlanTask>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTask {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub prompt: Option<String>,
    pub agents: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub verify: Option<Vec<String>>,
    #[serde(default)]
    pub allow_overlap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTaskSpec {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub agents: Vec<ProfileId>,
    pub depends_on: Vec<String>,
    pub scope: Vec<String>,
    pub verify: Option<Vec<String>>,
    pub allow_overlap: bool,
}

/// `^[a-z0-9][a-z0-9-]{0,39}$`
fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Parses and validates a plan. Returns the tasks in a stable topological
/// order (file order when unconstrained), or every error found.
pub fn parse_plan(text: &str, cfg: &HerdConfig) -> Result<Vec<PlannedTaskSpec>, Vec<String>> {
    let file: PlanFile = toml::from_str(text).map_err(|e| vec![format!("invalid TOML: {e}")])?;
    if file.tasks.is_empty() {
        return Err(vec!["plan has no tasks".to_string()]);
    }

    let mut errors = Vec::new();
    // Index (in file order) of the first task holding each valid id.
    let mut first_index: HashMap<&str, usize> = HashMap::new();
    let mut specs: Vec<Option<PlannedTaskSpec>> = Vec::new();

    for (i, t) in file.tasks.iter().enumerate() {
        if !valid_id(&t.id) {
            errors.push(format!("task #{}: invalid id \"{}\"", i + 1, t.id));
            specs.push(None);
            continue;
        }
        let id = t.id.as_str();
        if first_index.contains_key(id) {
            errors.push(format!("task \"{id}\": duplicate id"));
        } else {
            first_index.insert(id, i);
        }
        if t.title.trim().is_empty() {
            errors.push(format!("task \"{id}\": title is empty"));
        }
        if t.agents.is_empty() {
            errors.push(format!("task \"{id}\": no agents"));
        }
        let mut agents = Vec::new();
        let mut seen = HashSet::new();
        for p in &t.agents {
            match ProfileId::parse(p) {
                Ok(pid) if cfg.profiles.contains_key(p) => {
                    if seen.insert(p.as_str()) {
                        let kind = cfg.profiles[p].kind;
                        if !kind.is_runnable() {
                            errors.push(format!(
                                "task \"{id}\": profile \"{p}\" ({}) is not implemented yet",
                                kind.as_str()
                            ));
                        }
                        agents.push(pid);
                    } else {
                        errors.push(format!("task \"{id}\": profile \"{p}\" listed twice"));
                    }
                }
                _ => errors.push(format!("task \"{id}\": unknown profile \"{p}\"")),
            }
        }
        // A task wider than max_parallel could never start and would hold up
        // every task queued after it.
        if agents.len() > cfg.project.max_parallel as usize {
            errors.push(format!(
                "task \"{id}\": needs {} agents but max_parallel is {}",
                agents.len(),
                cfg.project.max_parallel
            ));
        }
        for d in &t.depends_on {
            if d == id {
                errors.push(format!("task \"{id}\": depends on itself"));
            } else if !first_index.contains_key(d.as_str()) && !later_has(&file.tasks, i, d) {
                errors.push(format!("task \"{id}\": depends on unknown task \"{d}\""));
            }
        }
        specs.push(Some(PlannedTaskSpec {
            id: t.id.clone(),
            title: t.title.clone(),
            prompt: t.prompt.clone().unwrap_or_else(|| t.title.clone()),
            agents,
            depends_on: t.depends_on.clone(),
            scope: t.scope.clone(),
            verify: t.verify.clone(),
            allow_overlap: t.allow_overlap,
        }));
    }

    // Dependency graph over first occurrences of valid ids.
    let n = file.tasks.len();
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &i in first_index.values() {
        for d in &file.tasks[i].depends_on {
            if let Some(&j) = first_index.get(d.as_str())
                && j != i
                && !edges[i].contains(&j)
            {
                edges[i].push(j);
            }
        }
        edges[i].sort_unstable();
    }
    errors.extend(find_cycles(&file.tasks, &edges, &first_index));

    if !errors.is_empty() {
        return Err(errors);
    }

    // Kahn's algorithm with file-order priority.
    let mut emitted = vec![false; n];
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let next = (0..n)
            .find(|&i| !emitted[i] && edges[i].iter().all(|&d| emitted[d]))
            .expect("no cycles, so a task is always ready");
        emitted[next] = true;
        out.push(
            specs[next]
                .clone()
                .expect("no errors, so every spec exists"),
        );
    }
    Ok(out)
}

fn later_has(tasks: &[PlanTask], after: usize, id: &str) -> bool {
    tasks
        .iter()
        .enumerate()
        .skip(after + 1)
        .any(|(_, t)| t.id == id && valid_id(&t.id))
}

/// Three-colour DFS in file order; one error per distinct cycle.
fn find_cycles(
    tasks: &[PlanTask],
    edges: &[Vec<usize>],
    first_index: &HashMap<&str, usize>,
) -> Vec<String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Color {
        White,
        Grey,
        Black,
    }
    fn visit(
        u: usize,
        edges: &[Vec<usize>],
        color: &mut [Color],
        stack: &mut Vec<usize>,
        cycles: &mut Vec<Vec<usize>>,
    ) {
        color[u] = Color::Grey;
        stack.push(u);
        for &v in &edges[u] {
            match color[v] {
                Color::White => visit(v, edges, color, stack, cycles),
                Color::Grey => {
                    let pos = stack
                        .iter()
                        .position(|&x| x == v)
                        .expect("grey is on stack");
                    cycles.push(stack[pos..].to_vec());
                }
                Color::Black => {}
            }
        }
        stack.pop();
        color[u] = Color::Black;
    }

    let mut color = vec![Color::White; tasks.len()];
    let mut cycles = Vec::new();
    let mut order: Vec<usize> = first_index.values().copied().collect();
    order.sort_unstable();
    for u in order {
        if color[u] == Color::White {
            visit(u, edges, &mut color, &mut Vec::new(), &mut cycles);
        }
    }

    let mut seen: HashSet<BTreeSet<usize>> = HashSet::new();
    let mut errors = Vec::new();
    for mut c in cycles {
        if !seen.insert(c.iter().copied().collect()) {
            continue;
        }
        let start = c
            .iter()
            .enumerate()
            .min_by_key(|(_, v)| **v)
            .map(|(p, _)| p)
            .unwrap_or(0);
        c.rotate_left(start);
        let mut path: Vec<&str> = c.iter().map(|&i| tasks[i].id.as_str()).collect();
        path.push(path[0]);
        errors.push(format!("dependency cycle: {}", path.join(" -> ")));
    }
    errors
}

/// `(task id, command)` pairs whose verify command is not literally in
/// `cfg.verify.commands`.
pub fn foreign_verify(tasks: &[PlannedTaskSpec], cfg: &HerdConfig) -> Vec<(String, String)> {
    tasks
        .iter()
        .flat_map(|t| {
            t.verify
                .iter()
                .flatten()
                .filter(|c| !cfg.verify.commands.contains(c))
                .map(|c| (t.id.clone(), c.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> HerdConfig {
        HerdConfig::from_toml_str(
            "[verify]\ncommands = [\"cargo test\"]\n\
             [profiles.a]\nkind = \"exec\"\ncommand = [\"x\"]\n\
             [profiles.b]\nkind = \"exec\"\ncommand = [\"x\"]\n",
        )
        .unwrap()
    }

    fn ids(v: &[PlannedTaskSpec]) -> Vec<&str> {
        v.iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn parses_minimal_and_defaults() {
        let t = parse_plan(
            "[[task]]\nid = \"t\"\ntitle = \"Do it\"\nagents = [\"a\"]\n",
            &cfg(),
        )
        .unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt, "Do it");
        assert!(t[0].depends_on.is_empty() && t[0].scope.is_empty());
        assert_eq!(t[0].verify, None);
        assert!(!t[0].allow_overlap);
        assert_eq!(t[0].agents, vec![ProfileId::parse("a").unwrap()]);
    }

    #[test]
    fn orders_topologically() {
        let text = "[[task]]\nid=\"b\"\ntitle=\"b\"\nagents=[\"a\"]\ndepends_on=[\"a\"]\n\
                    [[task]]\nid=\"c\"\ntitle=\"c\"\nagents=[\"a\"]\n\
                    [[task]]\nid=\"a\"\ntitle=\"a\"\nagents=[\"a\"]\n";
        // b waits for a; c keeps its place relative to the rest.
        assert_eq!(ids(&parse_plan(text, &cfg()).unwrap()), ["c", "a", "b"]);
    }

    #[test]
    fn reports_all_errors() {
        let text = "[[task]]\nid=\"x\"\ntitle=\"x\"\nagents=[\"a\"]\n\
                    [[task]]\nid=\"x\"\ntitle=\"x\"\nagents=[\"nope\"]\ndepends_on=[\"ghost\", \"x\"]\n";
        let errs = parse_plan(text, &cfg()).unwrap_err();
        assert_eq!(
            errs,
            [
                "task \"x\": duplicate id",
                "task \"x\": unknown profile \"nope\"",
                "task \"x\": depends on unknown task \"ghost\"",
                "task \"x\": depends on itself",
            ]
        );
    }

    #[test]
    fn reports_per_task_checks() {
        let text = "[[task]]\nid=\"Bad\"\ntitle=\"\"\nagents=[]\n\
                    [[task]]\nid=\"ok\"\ntitle=\"  \"\nagents=[]\n\
                    [[task]]\nid=\"two\"\ntitle=\"t\"\nagents=[\"a\",\"a\"]\n";
        assert_eq!(
            parse_plan(text, &cfg()).unwrap_err(),
            [
                "task #1: invalid id \"Bad\"",
                "task \"ok\": title is empty",
                "task \"ok\": no agents",
                "task \"two\": profile \"a\" listed twice",
            ]
        );
        assert_eq!(parse_plan("", &cfg()).unwrap_err(), ["plan has no tasks"]);
    }

    #[test]
    fn detects_cycle() {
        let text = "[[task]]\nid=\"a\"\ntitle=\"a\"\nagents=[\"a\"]\ndepends_on=[\"b\"]\n\
                    [[task]]\nid=\"b\"\ntitle=\"b\"\nagents=[\"a\"]\ndepends_on=[\"a\"]\n";
        assert_eq!(
            parse_plan(text, &cfg()).unwrap_err(),
            ["dependency cycle: a -> b -> a"]
        );
    }

    #[test]
    fn rejects_unknown_field() {
        let errs = parse_plan(
            "[[task]]\nid=\"t\"\ntitle=\"t\"\nagents=[\"a\"]\npriority=1\n",
            &cfg(),
        )
        .unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("invalid TOML: "), "{errs:?}");
    }

    #[test]
    fn invalid_toml() {
        let errs = parse_plan("[[task", &cfg()).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].starts_with("invalid TOML: "));
    }

    #[test]
    fn foreign_verify_lists_new_commands() {
        let text = "[[task]]\nid=\"t\"\ntitle=\"t\"\nagents=[\"a\"]\n\
                    verify=[\"cargo test\", \"make lint\"]\n";
        let t = parse_plan(text, &cfg()).unwrap();
        assert_eq!(
            foreign_verify(&t, &cfg()),
            [("t".to_string(), "make lint".to_string())]
        );
    }

    #[test]
    fn rejects_task_wider_than_max_parallel() {
        let cfg = HerdConfig::from_toml_str(
            "[project]\nmax_parallel = 1\n\
             [profiles.a]\nkind = \"exec\"\ncommand = [\"x\"]\n\
             [profiles.b]\nkind = \"exec\"\ncommand = [\"x\"]\n",
        )
        .unwrap();
        let errs = parse_plan(
            "[[task]]\nid=\"w\"\ntitle=\"w\"\nagents=[\"a\",\"b\"]\n",
            &cfg,
        )
        .unwrap_err();
        assert_eq!(errs, ["task \"w\": needs 2 agents but max_parallel is 1"]);
    }

    #[test]
    fn accepts_every_profile_kind() {
        let cfg = HerdConfig::from_toml_str(
            "[project]\nmax_parallel = 5\n\
             [profiles.a]\nkind = \"exec\"\ncommand = [\"x\"]\n\
             [profiles.c]\nkind = \"codex\"\nhome = \"/h\"\n\
             [profiles.l]\nkind = \"local\"\nhome = \"/l\"\nendpoint = \"http://x\"\nmodel = \"m\"\n\
             [profiles.g]\nkind = \"antigravity\"\n\
             [profiles.k]\nkind = \"claude\"\nconfig_dir = \"/k\"\n",
        )
        .unwrap();
        let t = parse_plan(
            "[[task]]\nid=\"t\"\ntitle=\"t\"\nagents=[\"a\",\"c\",\"l\",\"g\",\"k\"]\n",
            &cfg,
        )
        .unwrap();
        assert_eq!(t[0].agents.len(), 5);
    }

    #[test]
    fn skeleton_has_header_and_reason() {
        assert_eq!(
            skeleton("no file"),
            format!("{SKELETON_HEADER}# The planner did not produce a usable plan: no file\n")
        );
    }
}
