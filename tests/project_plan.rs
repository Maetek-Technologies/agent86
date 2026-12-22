//! Keeps the "Phase status" table at the top of `docs/PROJECT_PLAN.md` in step
//! with the project: the version being built and the release roadmap in
//! section 9. What it cannot check (work that changes no version and no
//! roadmap row) is a rule in CLAUDE.md.

use std::path::Path;

type Version = (u32, u32, u32);

const STATUSES: [&str; 4] = ["✅ Complete", "🚧 In progress", "📋 Planned", "💡 Proposed"];
const COMPLETE: &str = STATUSES[0];
const PLANNED: &str = STATUSES[2];

struct Phase {
    name: String,
    status: String,
    /// Inclusive ranges: `1.0.1 to 1.0.13` is one, `1.2.2 and 1.2.3` is two.
    releases: Vec<(Version, Version)>,
}

impl Phase {
    fn covers(&self, version: Version) -> bool {
        self.releases
            .iter()
            .any(|(first, last)| (*first..=*last).contains(&version))
    }
}

fn version(text: &str) -> Option<Version> {
    let text = text.trim_matches(|c: char| !c.is_ascii_digit());
    let mut parts = text.split('.').map(|part| part.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn releases(cell: &str) -> Vec<(Version, Version)> {
    let mut found: Vec<(Version, Version)> = Vec::new();
    let mut previous = "";
    for word in cell.split_whitespace() {
        if let Some(version) = version(word) {
            match found.last_mut() {
                Some(range) if previous == "to" => range.1 = version,
                _ => found.push((version, version)),
            }
        }
        previous = word;
    }
    found
}

/// The rows of the first table after `heading`, without its two header lines.
fn table<'a>(plan: &'a str, heading: &str) -> Vec<Vec<&'a str>> {
    plan.lines()
        .skip_while(|line| *line != heading)
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .skip(2)
        .map(|line| line.trim_matches('|').split('|').map(str::trim).collect())
        .collect()
}

fn plan() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/PROJECT_PLAN.md");
    std::fs::read_to_string(path).expect("the project plan")
}

fn phases(plan: &str) -> Vec<Phase> {
    let rows = table(plan, "## Phase status");
    assert!(!rows.is_empty(), "the plan has no Phase status table");
    rows.into_iter()
        .map(|cells| {
            assert_eq!(cells.len(), 4, "a phase row needs four cells: {cells:?}");
            Phase {
                name: cells[0].to_string(),
                status: cells[2].to_string(),
                releases: releases(cells[3]),
            }
        })
        .collect()
}

fn current() -> Version {
    version(env!("CARGO_PKG_VERSION")).expect("the package version")
}

#[test]
fn the_phase_table_leads_the_plan_and_uses_its_own_statuses() {
    let plan = plan();
    let first = plan.lines().find(|line| line.starts_with("## "));
    assert_eq!(first, Some("## Phase status"));
    for phase in phases(&plan) {
        assert!(
            STATUSES
                .iter()
                .any(|status| phase.status.starts_with(status)),
            "{}: unknown status {:?}",
            phase.name,
            phase.status
        );
    }
}

#[test]
fn the_phase_table_matches_the_version_being_built() {
    let phases = phases(&plan());
    let current = current();
    assert!(
        phases
            .iter()
            .any(|phase| phase.status.starts_with(COMPLETE) && phase.covers(current)),
        "no complete phase in docs/PROJECT_PLAN.md's Phase status table names \
         release {}: update the table with the version",
        env!("CARGO_PKG_VERSION")
    );
    for phase in &phases {
        for (_, last) in &phase.releases {
            assert!(
                !(phase.status.starts_with(PLANNED) && *last <= current),
                "{}: still planned, but its release is out",
                phase.name
            );
            assert!(
                !(phase.status.starts_with(COMPLETE) && *last > current),
                "{}: complete, but its release is not out",
                phase.name
            );
        }
    }
}

#[test]
fn every_release_on_the_roadmap_is_in_the_phase_table() {
    let plan = plan();
    let phases = phases(&plan);
    let roadmap = table(&plan, "### Release roadmap to 1.1.0 and after");
    assert!(!roadmap.is_empty(), "the plan has no release roadmap table");
    for row in roadmap {
        let release = version(row[0]).expect("a roadmap row starts with its release");
        assert!(
            phases.iter().any(|phase| phase.covers(release)),
            "release {} is on the roadmap but not in the Phase status table",
            row[0]
        );
    }
}

#[test]
fn releases_are_read_from_a_cell() {
    assert_eq!(
        releases("1.0.1 to 1.0.13 (2026-10-28 to 2026-11-01)"),
        [((1, 0, 1), (1, 0, 13))]
    );
    assert_eq!(
        releases("1.2.0, 1.2.1, and 1.2.3 (2026-11-22)"),
        [
            ((1, 2, 0), (1, 2, 0)),
            ((1, 2, 1), (1, 2, 1)),
            ((1, 2, 3), (1, 2, 3))
        ]
    );
    assert!(releases("Not assigned").is_empty());
}
