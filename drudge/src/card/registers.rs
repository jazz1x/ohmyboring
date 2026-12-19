//! The register reads and the candidate queue (`card_registers.py` · `card._nodes.read_registers`).
//!
//! One project's four engine registers are read through the door; the advise loop then walks one
//! queue across every active project plus the unassigned bucket, 아직 subjects first.

use super::Stop;
use super::door::Door;
use super::py::{Exc, Py, sorted_keys_repr};
use super::types::{ANSWER_REGISTERS, BOTTLENECK_REGISTERS};
use std::collections::BTreeSet;

/// The days a project counts as active.
pub const PROJECT_ACTIVE_DAYS: i64 = 14;

/// One project's four registers: the text the engine answered with and the note paths it names.
#[derive(Debug, Clone, Default)]
pub struct Registers {
    pub texts: Vec<(&'static str, String)>,
    pub sources: Vec<(&'static str, Vec<String>)>,
}

impl Registers {
    /// `registers.sources.get(name, [])`.
    pub fn sources_of(&self, name: &str) -> &[String] {
        self.sources
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(&[][..], |(_, v)| v.as_slice())
    }
}

/// The projects in call order and each one's registers; a project named twice is read twice and
/// keeps its first place with its last answer, as a dict does.
#[derive(Debug, Default)]
pub struct ProjectRegisters {
    order: Vec<String>,
    by_project: Vec<(String, Registers)>,
}

impl ProjectRegisters {
    pub fn get(&self, project: &str) -> Option<&Registers> {
        self.by_project
            .iter()
            .find(|(p, _)| p == project)
            .map(|(_, r)| r)
    }

    /// The `projects` list of the state, duplicates and all.
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// `project_registers.items()`.
    pub fn items(&self) -> impl Iterator<Item = &(String, Registers)> {
        self.by_project.iter()
    }

    fn put(&mut self, project: &str, registers: Registers) {
        match self.by_project.iter_mut().find(|(p, _)| p == project) {
            Some(slot) => slot.1 = registers,
            None => self.by_project.push((project.to_owned(), registers)),
        }
    }
}

fn note_path(node: &Py) -> Result<Option<String>, Exc> {
    if !node.truthy() {
        return Ok(None);
    }
    Ok(node.get_truthy("source_path")?.map(Py::text))
}

/// `_recurrence_text`: one `* subject — predicate — value` line per row that has any.
fn recurrence_text(rows: &[Py]) -> Result<String, Exc> {
    let mut lines = Vec::new();
    for row in rows {
        let newer = row.get("newer")?.filter(|v| v.truthy());
        let mut parts = Vec::new();
        if let Some(newer) = newer {
            for key in ["subject", "predicate", "value"] {
                if let Some(v) = newer.get_truthy(key)? {
                    parts.push(v.text());
                }
            }
        }
        let head = parts.join(" — ");
        if !head.is_empty() {
            lines.push(format!("* {head}"));
        }
    }
    Ok(lines.join("\n"))
}

/// `_recurrence_paths`: every note path a recurrence row names, sorted, each once.
fn recurrence_paths(rows: &[Py]) -> Result<Vec<String>, Exc> {
    let mut out = BTreeSet::new();
    for row in rows {
        let newer = row.get("newer")?.cloned().unwrap_or(Py::None);
        if let Some(path) = note_path(&newer)? {
            out.insert(path);
        }
        if let Some(older) = row.get_truthy("older")? {
            for each in older.iterate()? {
                if let Some(path) = note_path(&each)? {
                    out.insert(path);
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// `collect_registers(fetch, project)`: next_actions, risks, stalled, then recurrences. An answer
/// of another shape is refused — half a register set means grounding on nothing.
pub async fn collect(door: &Door, project: &str) -> Result<Registers, Stop> {
    let mut registers = Registers::default();
    for name in ANSWER_REGISTERS {
        let data = door.fetch(&format!("/{name}"), project).await?;
        let answer = data.get("answer").map_err(Exc::crash)?;
        let srcs = data.get("sources").map_err(Exc::crash)?;
        let (Some(Py::Str(answer)), Some(Py::List(srcs))) = (answer, srcs) else {
            return Err(Stop::Refused(format!(
                "register {name}: expected {{answer, sources}}, got keys {}",
                sorted_keys_repr(&data)
            )));
        };
        registers.texts.push((name, answer.clone()));
        registers
            .sources
            .push((name, srcs.iter().map(Py::text).collect()));
    }
    let data = door.fetch("/recurrences", project).await?;
    let Some(Py::List(rows)) = data.get("rows").map_err(Exc::crash)? else {
        return Err(Stop::Refused(format!(
            "register recurrences: expected rows list, got keys {}",
            sorted_keys_repr(&data)
        )));
    };
    registers
        .texts
        .push(("recurrences", recurrence_text(rows).map_err(Exc::crash)?));
    registers
        .sources
        .push(("recurrences", recurrence_paths(rows).map_err(Exc::crash)?));
    Ok(registers)
}

/// `_live_active_projects(days)`: the door's own `GET /projects?active_days=N`.
pub async fn active_projects(door: &Door, days: i64) -> Result<Vec<String>, Stop> {
    let payload = door.json(&format!("/projects?active_days={days}")).await?;
    let mut out = Vec::new();
    for item in payload
        .item("projects")
        .and_then(Py::iterate)
        .map_err(Exc::crash)?
    {
        out.push(item.item("project").map_err(Exc::crash)?.text());
    }
    Ok(out)
}

/// `read_registers`: the active projects, then the unassigned bucket (`""`), each read in turn.
pub async fn read_all(door: &Door) -> Result<ProjectRegisters, Stop> {
    let mut projects = active_projects(door, PROJECT_ACTIVE_DAYS).await?;
    projects.push(String::new());
    let mut all = ProjectRegisters::default();
    for project in &projects {
        let registers = collect(door, project).await?;
        all.put(project, registers);
    }
    all.order = projects;
    Ok(all)
}

/// The register `subject` leads the queue under when cross_check named it: the first bottleneck
/// register that lists it, else the first of them.
fn leading_register(registers: &Registers, subject: &str) -> &'static str {
    BOTTLENECK_REGISTERS
        .into_iter()
        .find(|name| registers.sources_of(name).iter().any(|s| s == subject))
        .unwrap_or(BOTTLENECK_REGISTERS[0])
}

/// One `(project, subject, register)` of the advise queue.
pub type Candidate = (String, String, &'static str);

/// `merge_project_candidates`: one queue across every project. `priority` — cross_check's
/// 아직 pairs — leads whichever project they came from; a subject is queued once overall, so the
/// same string in two projects cannot spend two of the eight calls.
pub fn merge_candidates(all: &ProjectRegisters, priority: &[(String, String)]) -> Vec<Candidate> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for (project, subject) in priority {
        if seen.contains(subject) {
            continue;
        }
        let Some(registers) = all.get(project) else {
            continue;
        };
        seen.insert(subject.clone());
        out.push((
            project.clone(),
            subject.clone(),
            leading_register(registers, subject),
        ));
    }
    for project in all.order() {
        let Some(registers) = all.get(project) else {
            continue;
        };
        for name in BOTTLENECK_REGISTERS {
            for subject in registers.sources_of(name) {
                if seen.insert(subject.clone()) {
                    out.push((project.clone(), subject.clone(), name));
                }
            }
        }
    }
    out
}
