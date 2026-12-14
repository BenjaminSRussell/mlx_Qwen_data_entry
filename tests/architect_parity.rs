//! Parity with the ORIGINAL `architect/architect.py`. `tests/golden/architect_expected.json` is produced by
//! `tests/golden/gen_architect_golden.py` running the unchanged Python (MLX model stubbed out).

use qwendba::architect::*;
use qwendba::models::WorkloadSnapshot;
use qwendba::pyjson::{dumps_py, PyValue};
use qwendba::ts::Ts;
use serde_json::Value;
use std::cell::RefCell;
use std::path::Path;

fn expected() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/architect_expected.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

struct Fake {
    response: String,
    prompts: RefCell<Vec<String>>,
}

impl RecommendationModel for Fake {
    fn generate(&self, prompt: &str) -> Result<String, String> {
        self.prompts.borrow_mut().push(prompt.to_string());
        Ok(self.response.clone())
    }
    fn model_name(&self) -> String {
        "Qwen/Qwen2.5-7B-Instruct".into()
    }
}

fn read_normalised(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap().replace("\r\n", "\n")
}

#[test]
fn architect_matches_python() {
    let g = expected();
    let now = Ts::from_iso(g["fixed_now"].as_str().unwrap()).unwrap();
    let id = g["fixed_id"].as_str().unwrap();
    let name = g["model_name"].as_str().unwrap();
    let version = g["model_version"].as_str().unwrap();
    let focus: Vec<String> = g["focus_areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let snap = WorkloadSnapshot::from_json(&g["snapshot"]).unwrap();
    let cases = g["cases"].as_array().unwrap();
    assert!(cases.len() >= 60, "only {} cases", cases.len());

    for (i, c) in cases.iter().enumerate() {
        let resp = c["response"].as_str().unwrap();
        let ctx = format!("case {i}: {:.80}", resp);

        // _parse_response
        let parsed = parse_response(resp);
        let data = match (&c["parse"]["exc"], &parsed) {
            (Value::String(exc), Err(e)) => {
                assert_eq!(e.class_name(), exc, "{ctx}");
                None
            }
            (Value::String(exc), Ok(v)) => panic!("{ctx}: Python raised {exc}, Rust gave {v:?}"),
            (_, Err(e)) => panic!("{ctx}: Rust raised {e}"),
            (_, Ok(v)) => {
                let want = c["parse"]["ok"].as_str();
                assert_eq!(
                    v.as_ref().map(|v| dumps_py(v, None, true)).as_deref(),
                    want,
                    "{ctx}"
                );
                v.clone()
            }
        };

        // _create_recommendation + _output_recommendation (file)
        match (data, c.get("create")) {
            (Some(PyValue::Dict(d)), Some(want)) => {
                let got = create_recommendation(&d, id, now, Some(name), Some(version));
                match (&want["exc"], got) {
                    (Value::String(exc), Err(e)) => assert_eq!(e.class_name(), exc, "{ctx}"),
                    (Value::String(exc), Ok(_)) => {
                        panic!("{ctx}: Python raised {exc}, Rust succeeded")
                    }
                    (_, Err(e)) => panic!("{ctx}: Rust raised {e}"),
                    (_, Ok(rec)) => {
                        let dir = tempfile::tempdir().unwrap();
                        let out = output_recommendation(&rec, Some("file"), dir.path()).unwrap();
                        let Output::File(p) = out else {
                            panic!("{ctx}: no file")
                        };
                        assert_eq!(
                            p.file_name().unwrap().to_str().unwrap(),
                            format!("recommendation_{}.json", rec.recommendation_id)
                        );
                        assert_eq!(read_normalised(&p), want["ok"].as_str().unwrap(), "{ctx}");
                    }
                }
            }
            (None, None) => {}
            (d, w) => panic!("{ctx}: create mismatch: rust data {d:?}, golden {w:?}"),
        }

        // generate_recommendation with a fake model
        let arch = Architect {
            model: Fake {
                response: resp.to_string(),
                prompts: RefCell::new(vec![]),
            },
            settings: ArchitectSettings {
                model_version: version.to_string(),
                focus_areas: focus.clone(),
                destination: Some("file".into()),
                ..Default::default()
            },
        };
        let inp = Inputs {
            snapshots: std::slice::from_ref(&snap),
            evals: &[],
            schema: None,
            current_config: None,
            now,
            default_id: id,
        };
        let got = arch.generate_recommendation(&inp).map(|r| r.to_pretty());
        assert_eq!(got.as_deref(), c["generate"].as_str(), "{ctx}: generate");
        assert_eq!(
            arch.model.prompts.borrow().as_slice(),
            [g["prompt"].as_str().unwrap().to_string()],
            "{ctx}: prompt"
        );
    }
}

#[test]
fn output_destinations_match_python() {
    let g = expected();
    let now = Ts::from_iso(g["fixed_now"].as_str().unwrap()).unwrap();
    let full = g["cases"][0]["response"].as_str().unwrap();
    let Some(PyValue::Dict(d)) = parse_response(full).unwrap() else {
        panic!()
    };
    let rec = create_recommendation(&d, "x", now, Some("m"), Some("v")).unwrap();
    for (dest, want) in g["destinations"].as_object().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let d = (dest != "None").then_some(dest.as_str());
        let out = output_recommendation(&rec, d, dir.path()).unwrap();
        let files: Vec<String> = std::fs::read_dir(dir.path().join("recommendations"))
            .map(|rd| {
                rd.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        let want: Vec<String> = want
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(files, want, "destination {dest}");
        let expect = match dest.as_str() {
            "file" => Output::File(
                dir.path()
                    .join("recommendations")
                    .join("recommendation_rec-1.json"),
            ),
            "slack" => Output::SlackNotImplemented,
            _ => Output::Nothing,
        };
        assert_eq!(out, expect, "destination {dest}");
    }
}
