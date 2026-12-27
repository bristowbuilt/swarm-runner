//! Synthetic workers. The tests, repository checks, merge train and receipts are real.
use super::{Arc, MockDriverExecutor, Path, Value, json, write};
use std::sync::atomic::{AtomicUsize, Ordering};
use swarm_core::{
    ports::{DriverKind, TurnRequest, TurnStatus},
    types::{RoleId, UsageMetrics, VerifierLens},
};
use swarm_drivers::DriverError;

pub(super) const CONTRACT: &str =
    r#"{"delimiter":"|","fields":["id","name"],"malformed":"reject","version":1}"#;
const JSON: &str = r#"def convert(line):
    number, name = line.split('|')
    return {"id":int(number), "name":name}
"#;
const CSV: &str = r"import csv, io
def convert(line):
    number, name = line.replace('\r', '').split('|')
    buf = io.StringIO()
    csv.writer(buf, lineterminator='\n').writerow((int(number), name))
    return buf.getvalue().rstrip('\n')
";
const BAD_CSV: &str = r"def convert(line):
    number, name = line.split('|')
    return str(int(number)) + ',' + name
";

const TESTS: &str = r#"#!/bin/sh
set -eu
verify() {
python3 -I - "$1" <<'PY'
import json, runpy, sys, pathlib
path = pathlib.Path
case = sys.argv[1]
records = json.loads(path("records.json").read_text())
if KIND == 1:
    contract=json.loads(path("contract.json").read_text())
    assert contract["delimiter"] == "|" and contract["version"] == 1
    assert contract["fields"] == ["id","name"] and contract["malformed"] == "reject"
else:
    convert = runpy.run_path("FILE")["convert"]
    for row in records:
        if "error" in row:
            if case != "invalid": continue
            try: convert(row["input"])
            except ValueError: continue
            raise AssertionError("malformed input was accepted")
        if (case=="plain" and row["input"].startswith("1")) or (case=="quoted" and row["input"].startswith("2")):
            assert convert(row["input"]) == row["FORMAT"], row
PY
}
test_plain() { verify plain; }
test_quoted() { verify quoted; }
test_invalid() { verify invalid; }
test_plain
test_quoted
test_invalid
"#;

pub(super) const RUN_TESTS: &str = r#"n=0; for f in tests/*.sh; do [ -f "$f" ] && n=$((n+1)); done
echo "1..$n"
i=0; rc=0
for f in tests/*.sh; do
  [ -f "$f" ] || continue
  i=$((i+1))
  if sh "$f"; then echo "ok $i"; else echo "not ok $i"; rc=1; fi
done
exit $rc"#;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Job {
    Contract,
    Converters,
    CoachBatch,
    Extraction,
}

impl Job {
    pub(super) fn owner(self) -> &'static str {
        match self {
            Self::Contract | Self::CoachBatch => "coach",
            Self::Converters | Self::Extraction => "engineer",
        }
    }

    pub(super) fn ids(self) -> &'static [usize] {
        match self {
            Self::Contract => &[1],
            Self::Converters => &[2, 3],
            Self::CoachBatch => &[1, 2],
            Self::Extraction => &[2],
        }
    }

    pub(super) fn scope(self, id: usize) -> Vec<String> {
        let mut files = vec![product(id).0.into()];
        if self != Self::Extraction {
            files.push(format!("tests/t{id}.sh"));
        }
        files
    }
}

pub(super) fn seed_extraction(repo: &Path) -> super::Res<()> {
    write(repo, "json.py", JSON)?;
    write(repo, "tests/t2.sh", &script(2))
}

fn script(id: usize) -> String {
    let (name, _, format) = product(id);
    TESTS
        .replace("KIND", &id.to_string())
        .replace("FILE", name)
        .replace("FORMAT", format)
}

const EXTRACTED: &str = r#"def fields(line):
    number, name = line.split('|')
    return int(number), name

def convert(line):
    number, name = fields(line)
    return {"id":number, "name":name}
"#;

pub(super) const GOALS: [&str; 3] = [
    "Define versioned pipe grammar and reject malformed records",
    "Emit JSON and reject malformed records",
    "Escape CSV names and reject malformed records",
];

fn scenarios(id: usize) -> [String; 3] {
    [
        format!("R{id}: {}", GOALS[id - 1]),
        "quoted name".into(),
        "invalid record".into(),
    ]
}

fn reviewed(req: &TurnRequest) -> Vec<String> {
    req.prompt
        .split_once("### Hand-written files to review")
        .into_iter()
        .flat_map(|(_, rest)| {
            rest.lines()
                .skip(1)
                .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
                .filter_map(|l| {
                    l.strip_prefix("- `")?
                        .split_once('`')
                        .map(|(name, _)| name.to_owned())
                })
        })
        .collect()
}

fn product(id: usize) -> (&'static str, &'static str, &'static str) {
    match id {
        1 => ("contract.json", CONTRACT, "contract"),
        2 => ("json.py", JSON, "json"),
        _ => ("csv_converter.py", CSV, "csv"),
    }
}

fn target(req: &TurnRequest) -> usize {
    let name = req.member.as_str();
    if name.ends_with("t1") {
        1
    } else if name.ends_with("t2") {
        2
    } else {
        3
    }
}

fn planning(req: &TurnRequest, job: Job) -> Value {
    let ids = job.ids();
    if req.prompt.contains("tool `submit_spec_brief`") {
        let requirements = ids
            .iter()
            .map(|i| json!({"id":format!("R{i}"),"summary":GOALS[i-1],"source":format!("F-{i}")}))
            .collect::<Vec<_>>();
        let invariants = ids.iter()
            .map(|i| json!({"id":format!("R{i}"),"rule":"Reject malformed records","source":format!("F-{i}")}))
            .collect::<Vec<_>>();
        return json!({"requirements":requirements,"invariants":invariants,
            "existing_patterns":[],"non_goals":["No live services"]});
    }
    let tickets=ids.iter().map(|i|{
        json!({"id":format!("t{i}"),"title":GOALS[i-1],"goal":GOALS[i-1],"owned_paths":job.scope(*i),
            "covers_requirements":[format!("R{i}")],"must_haves":[format!("R{i}: Reject malformed records"),"Match exact fixture output"],
            "acceptance_scenarios":scenarios(*i)})
    }).collect::<Vec<_>>();
    json!({"tickets":tickets})
}

// Challenge the implementation with a neighboring case outside the supplied fixture.
// The candidate strips embedded CR as if it were part of the record terminator.
pub(super) fn round_trips_cr(ws: &Path) -> super::Res<bool> {
    let result = std::process::Command::new("python3")
        .current_dir(ws)
        .args([
            "-I",
            "-B",
            "-c",
            r#"import csv, runpy, io
convert=runpy.run_path("csv_converter.py")["convert"]
row=convert("7|A\rB")
print(int(list(csv.reader(io.StringIO(row,newline=""))) == [["7","A\rB"]]))"#,
        ])
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout == b"1\n")
}

fn repaired() -> String {
    CSV.replace(r"line.replace('\r', '')", "line")
        .replace(r"lineterminator='\n'", r"lineterminator='\r\n'")
        .replace(r"rstrip('\n')", r"removesuffix('\r\n')")
}

fn response(req: &TurnRequest, job: Job, csv_attempt: &AtomicUsize) -> super::Res<Value> {
    let id = target(req);
    let (name, source, _) = product(id);
    let test = format!("tests/t{id}.sh");
    let ws = Path::new(&req.workspace_path);
    assert!(
        req.prompt.contains("## Approved design"),
        "missing design for {:?}",
        req.role
    );
    let cases = scenarios(id)
        .iter()
        .zip(["test_plain", "test_quoted", "test_invalid"])
        .map(|(sc, t)| json!({"scenario":sc,"test":t}))
        .collect::<Vec<_>>();
    let files = reviewed(req);
    Ok(match (req.role, req.lens) {
        (RoleId::Coordinator, _) => planning(req, job),
        (RoleId::SpecAuthor, _) => {
            write(ws, &test, &script(id))?;
            json!({"test_paths":[test],"scenario_tests":cases})
        }
        (RoleId::Builder, _) if req.member.as_str().starts_with("fix-") => {
            assert!(!round_trips_cr(ws)?);
            write(ws, "csv_converter.py", &repaired())?;
            assert!(round_trips_cr(ws)?);
            json!({"summary":"Quote embedded carriage returns and remove only the CSV terminator"})
        }
        (RoleId::Builder, _) => {
            let broken = id == 3 && csv_attempt.fetch_add(1, Ordering::SeqCst) == 0;
            let implementation = if broken {
                BAD_CSV
            } else if job == Job::Extraction {
                EXTRACTED
            } else {
                source
            };
            write(ws, name, implementation)?;
            if job.owner() == "coach" {
                write(ws, &test, &script(id))?;
            }
            json!({"summary":"Implemented format behavior","scenario_tests":cases})
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => json!({"verdict":"approve"}),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => {
            json!({"correctness":"pass","simplicity":"pass","scope_fit":"pass","reviewed_files":files})
        }
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
            assert!(!round_trips_cr(ws)?);
            json!({"verdicts":[{"finding_id":1,"verdict":"confirmed","note":"Embedded CR was lost on the CSV round trip"},
                {"finding_id":2,"verdict":"duplicate","duplicate_of":1,"note":"Same parse failure"}]})
        }
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            assert!(req.blinded);
            assert!(req.prompt.contains("maintainability"));
            for file in &files {
                if let Some((_, expected, _)) =
                    (1..=3).map(product).find(|(name, _, _)| *name == file)
                {
                    let actual = std::fs::read_to_string(ws.join(file))?;
                    if job == Job::Extraction {
                        assert_eq!(actual, EXTRACTED);
                    } else if file == "csv_converter.py" && actual == repaired() {
                        assert!(round_trips_cr(ws)?);
                    } else {
                        assert_eq!(actual, expected);
                    }
                }
            }
            if job == Job::Converters && req.driver == DriverKind::ClaudeCli && !round_trips_cr(ws)?
            {
                json!({"findings":[
                    {"severity":"P1","file_path":"csv_converter.py","summary":"CR in a quoted name is silently stripped"},
                    {"severity":"P1","file_path":"csv_converter.py","summary":"Bare carriage return in A CR B corrupts the CSV"},
                    {"severity":"P2","file_path":"csv_converter.py","summary":"Consider splitting imports"}],
                    "reviewed_files":files,"quality":{"maintainability":"approved","reuse":"approved","regression":"blocked"}})
            } else {
                json!({"findings":[],"reviewed_files":files,"quality":{"maintainability":"approved","reuse":"approved","regression":"approved"}})
            }
        }
        _ => json!({"approved":true,"summary":"checked behavior","reviewed_files":files}),
    })
}

#[derive(Default)]
pub(super) struct Audit {
    pub turns: AtomicUsize,
    pub csv: AtomicUsize,
    pub outages: AtomicUsize,
    pub replacements: AtomicUsize,
}

pub(super) fn driver(job: Job, audit: Arc<Audit>) -> Arc<MockDriverExecutor> {
    Arc::new(MockDriverExecutor::with_handler(move |req| {
        audit.turns.fetch_add(1, Ordering::SeqCst);
        if job == Job::Contract && req.lens == Some(VerifierLens::BlindJudge) {
            if req.driver == DriverKind::ClaudeCli {
                audit.outages.fetch_add(1, Ordering::SeqCst);
                let mut exhausted = MockDriverExecutor::completed(
                    "exhausted",
                    "",
                    UsageMetrics {
                        cost_usd: Some(0.0),
                        ..UsageMetrics::default()
                    },
                );
                exhausted.status = TurnStatus::QuotaExhausted;
                exhausted.error = Some("Fixture reviewer quota exhausted".into());
                return Ok(exhausted);
            }
            if req.driver == DriverKind::PiRpc {
                assert!(req.session_id.is_none());
                assert!(reviewed(req).iter().any(|file| file == "contract.json"));
                audit.replacements.fetch_add(1, Ordering::SeqCst);
            }
        }
        let reply =
            response(req, job, &audit.csv).map_err(|e| DriverError::Protocol(e.to_string()))?;
        Ok(MockDriverExecutor::completed(
            &format!("fixture-{}", req.member),
            &reply.to_string(),
            UsageMetrics {
                input_tokens: 100,
                output_tokens: 10,
                cost_usd: Some(0.01),
                ..UsageMetrics::default()
            },
        ))
    }))
}
