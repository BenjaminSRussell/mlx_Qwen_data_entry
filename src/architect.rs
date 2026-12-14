//! Model-independent part of the Qwen architect (port of `architect/architect.py`): response parsing,
//! building the `Recommendation`, the output destinations and the `generate_recommendation` / `run` flow.
//! The MLX model (`architect/model.py`) is not ported; any [`RecommendationModel`] can drive the flow.
//! Model name/version, the id fallback and the timestamp are parameters so output is reproducible.

use crate::models::{EvalResult, WorkloadSnapshot};
use crate::prompt::PromptBuilder;
use crate::pyjson::{dict_get, dumps_py, loads, LoadsError, PyDict, PyValue};
use crate::ts::Ts;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// A text-generation backend (the Python `QwenModel`).
pub trait RecommendationModel {
    fn generate(&self, prompt: &str) -> Result<String, String>;
    fn model_name(&self) -> String;
}

/// `QwenArchitect._parse_response`: the text from the first `{` to the last `}` through `json.loads`.
/// `Ok(None)` where Python returns `None` (no braces, or a `JSONDecodeError`); `Err` for the errors
/// Python lets escape (`ValueError` for an over-long int, `RecursionError`).
pub fn parse_response(response: &str) -> Result<Option<PyValue>, LoadsError> {
    let (Some(start), Some(last)) = (response.find('{'), response.rfind('}')) else {
        return Ok(None);
    };
    let end = last + 1;
    let json_str = if start < end {
        &response[start..end]
    } else {
        ""
    };
    match loads(json_str) {
        Ok(v) => Ok(Some(v)),
        Err(LoadsError::Decode(e)) => {
            eprintln!("JSON parsing error: {e}");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecommendationType {
    Index,
    QueryRewrite,
    SchemaChange,
    ConfigTuning,
    VectorParams,
}

impl RecommendationType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::QueryRewrite => "query_rewrite",
            Self::SchemaChange => "schema_change",
            Self::ConfigTuning => "config_tuning",
            Self::VectorParams => "vector_params",
        }
    }
    fn lookup(s: &str) -> Option<Self> {
        [
            Self::Index,
            Self::QueryRewrite,
            Self::SchemaChange,
            Self::ConfigTuning,
            Self::VectorParams,
        ]
        .into_iter()
        .find(|t| t.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
    fn lookup(s: &str) -> Option<Self> {
        [Self::Low, Self::Medium, Self::High]
            .into_iter()
            .find(|t| t.as_str() == s)
    }
}

/// The pydantic `Recommendation` as `_create_recommendation` fills it (the unset tracking fields are always
/// empty and are emitted by [`Recommendation::to_py_dict`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Recommendation {
    pub recommendation_id: String,
    pub recommendation_timestamp: Ts,
    pub priority: String,
    pub recommendation_type: RecommendationType,
    pub title: String,
    pub rationale: String,
    pub config_patch: PyDict,
    pub expected_effects: PyDict,
    pub expected_latency_improvement_percent: Option<f64>,
    pub expected_cost_reduction_percent: Option<f64>,
    pub risk_level: RiskLevel,
    pub risk_notes: Option<String>,
    pub migration_sql: Option<String>,
    pub rollback_sql: Option<String>,
    pub model_name: Option<String>,
    pub model_version: Option<String>,
    pub confidence_score: Option<f64>,
}

/// What `_create_recommendation` raises, by Python exception class.
#[derive(Debug, Clone, PartialEq)]
pub enum CreateError {
    /// An unhashable (list/dict) `recommendation_type` or `risk_level` used as a dict key.
    TypeError(String),
    /// `expected_effects` is present but not a dict, so `.get` fails.
    AttributeError(String),
    /// pydantic rejected one or more fields (their names).
    ValidationError(Vec<String>),
}

impl CreateError {
    pub fn class_name(&self) -> &'static str {
        match self {
            CreateError::TypeError(_) => "TypeError",
            CreateError::AttributeError(_) => "AttributeError",
            CreateError::ValidationError(_) => "ValidationError",
        }
    }
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CreateError::TypeError(m) | CreateError::AttributeError(m) => write!(f, "{m}"),
            CreateError::ValidationError(fields) => {
                write!(
                    f,
                    "validation error for Recommendation: {}",
                    fields.join(", ")
                )
            }
        }
    }
}

fn type_name(v: &PyValue) -> &'static str {
    match v {
        PyValue::None => "NoneType",
        PyValue::Bool(_) => "bool",
        PyValue::Int(_) => "int",
        PyValue::Float(_) => "float",
        PyValue::Str(_) => "str",
        PyValue::List(_) => "list",
        PyValue::Dict(_) => "dict",
    }
}

/// `{...}.get(value, default)`: a str is looked up, other hashables miss, list/dict raise `TypeError`.
fn map_key<T>(v: &PyValue, lookup: fn(&str) -> Option<T>, default: T) -> Result<T, CreateError> {
    match v {
        PyValue::Str(s) => Ok(lookup(s).unwrap_or(default)),
        PyValue::List(_) | PyValue::Dict(_) => Err(CreateError::TypeError(format!(
            "unhashable type: '{}'",
            type_name(v)
        ))),
        _ => Ok(default),
    }
}

/// pydantic-core's lax `str -> float`: trimmed Rust `f64` parse, then a retry with digit-separating `_` removed.
fn str_as_float(s: &str) -> Option<f64> {
    if let Ok(f) = s.trim().parse() {
        return Some(f);
    }
    if !s.contains('_') {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            let ok = i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(char::is_ascii_digit);
            if !ok {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    out.trim().parse().ok()
}

/// pydantic lax validation of `Optional[float]`.
fn opt_float(v: Option<&PyValue>) -> Result<Option<f64>, ()> {
    match v {
        None | Some(PyValue::None) => Ok(None),
        Some(PyValue::Bool(b)) => Ok(Some(if *b { 1.0 } else { 0.0 })),
        // float(int): an int beyond the f64 range overflows
        Some(PyValue::Int(s)) => s
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or(()),
        Some(PyValue::Float(f)) => Ok(Some(*f)),
        Some(PyValue::Str(s)) => str_as_float(s).map(Some).ok_or(()),
        Some(_) => Err(()),
    }
}

/// `QwenArchitect._create_recommendation`. `default_id` stands in for `str(uuid.uuid4())`, `now` for
/// `datetime.utcnow()`; `model_name` / `model_version` come from the model and `config.architect.model.quantization`.
pub fn create_recommendation(
    data: &[(String, PyValue)],
    default_id: &str,
    now: Ts,
    model_name: Option<&str>,
    model_version: Option<&str>,
) -> Result<Recommendation, CreateError> {
    let get = |k: &str| dict_get(data, k);
    let str_or = |k: &str, d: &str| get(k).cloned().unwrap_or(PyValue::Str(d.into()));

    let rec_type = map_key(
        &str_or("recommendation_type", "config_tuning"),
        RecommendationType::lookup,
        RecommendationType::ConfigTuning,
    )?;
    let risk_level = map_key(
        &str_or("risk_level", "medium"),
        RiskLevel::lookup,
        RiskLevel::Medium,
    )?;

    let empty = PyValue::Dict(Vec::new());
    let effects = get("expected_effects").unwrap_or(&empty);
    let PyValue::Dict(effects_dict) = effects else {
        return Err(CreateError::AttributeError(format!(
            "'{}' object has no attribute 'get'",
            type_name(effects)
        )));
    };

    // pydantic validation (collects every failing field)
    let mut bad: Vec<String> = Vec::new();
    let mut take = |k: &str, r: Result<(), ()>| {
        if r.is_err() {
            bad.push(k.to_string());
        }
    };
    let as_str = |v: PyValue| match v {
        PyValue::Str(s) => Ok(s),
        _ => Err(()),
    };
    let as_dict = |v: Option<&PyValue>| match v {
        None => Ok(Vec::new()),
        Some(PyValue::Dict(d)) => Ok(d.clone()),
        Some(_) => Err(()),
    };
    let as_opt_str = |v: Option<&PyValue>| match v {
        None | Some(PyValue::None) => Ok(None),
        Some(PyValue::Str(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    };
    // Each field: validate, record a failure under its name, fall back to a placeholder.
    macro_rules! field {
        ($k:expr, $r:expr) => {{
            let r = $r;
            take($k, r.as_ref().map(|_| ()).map_err(|_| ()));
            r.unwrap_or_default()
        }};
    }
    let recommendation_id = field!(
        "recommendation_id",
        as_str(str_or("recommendation_id", default_id))
    );
    let priority = field!("priority", as_str(str_or("priority", "medium")));
    let title = field!(
        "title",
        as_str(str_or("title", "Optimization Recommendation"))
    );
    let rationale = field!("rationale", as_str(str_or("rationale", "")));
    let config_patch = field!("config_patch", as_dict(get("config_patch")));
    let expected_effects = effects_dict.clone();
    let latency = field!(
        "expected_latency_improvement_percent",
        opt_float(dict_get(effects_dict, "latency_improvement_percent"))
    );
    let cost = field!(
        "expected_cost_reduction_percent",
        opt_float(dict_get(effects_dict, "cost_reduction_percent"))
    );
    let risk_notes = field!("risk_notes", as_opt_str(get("risk_notes")));
    let migration_sql = field!("migration_sql", as_opt_str(get("migration_sql")));
    let rollback_sql = field!("rollback_sql", as_opt_str(get("rollback_sql")));
    let confidence_score = field!("confidence_score", opt_float(get("confidence_score")));
    if !bad.is_empty() {
        return Err(CreateError::ValidationError(bad));
    }
    Ok(Recommendation {
        recommendation_id,
        recommendation_timestamp: now,
        priority,
        recommendation_type: rec_type,
        title,
        rationale,
        config_patch,
        expected_effects,
        expected_latency_improvement_percent: latency,
        expected_cost_reduction_percent: cost,
        risk_level,
        risk_notes,
        migration_sql,
        rollback_sql,
        model_name: model_name.map(str::to_string),
        model_version: model_version.map(str::to_string),
        confidence_score,
    })
}

fn py_str_opt(v: &Option<String>) -> PyValue {
    v.as_ref()
        .map_or(PyValue::None, |s| PyValue::Str(s.clone()))
}

fn py_float_opt(v: Option<f64>) -> PyValue {
    v.map_or(PyValue::None, PyValue::Float)
}

impl Recommendation {
    /// `recommendation.dict()` in field order, with the timestamp already rendered by `default=str`.
    pub fn to_py_dict(&self) -> PyValue {
        let s = |x: &str| PyValue::Str(x.to_string());
        let fields: Vec<(&str, PyValue)> = vec![
            ("recommendation_id", s(&self.recommendation_id)),
            (
                "recommendation_timestamp",
                s(&self.recommendation_timestamp.py_str()),
            ),
            ("status", s("pending")),
            ("priority", s(&self.priority)),
            ("workload_snapshot_ids", PyValue::List(vec![])),
            ("eval_result_ids", PyValue::List(vec![])),
            ("recommendation_type", s(self.recommendation_type.as_str())),
            ("title", s(&self.title)),
            ("rationale", s(&self.rationale)),
            ("config_patch", PyValue::Dict(self.config_patch.clone())),
            (
                "expected_effects",
                PyValue::Dict(self.expected_effects.clone()),
            ),
            (
                "expected_latency_improvement_percent",
                py_float_opt(self.expected_latency_improvement_percent),
            ),
            (
                "expected_cost_reduction_percent",
                py_float_opt(self.expected_cost_reduction_percent),
            ),
            ("risk_level", s(self.risk_level.as_str())),
            ("risk_notes", py_str_opt(&self.risk_notes)),
            ("migration_sql", py_str_opt(&self.migration_sql)),
            ("rollback_sql", py_str_opt(&self.rollback_sql)),
            ("approved_by", PyValue::None),
            ("approved_at", PyValue::None),
            ("implemented_by", PyValue::None),
            ("implemented_at", PyValue::None),
            ("actual_effects", PyValue::Dict(vec![])),
            ("implementation_notes", PyValue::None),
            ("model_name", py_str_opt(&self.model_name)),
            ("model_version", py_str_opt(&self.model_version)),
            ("confidence_score", py_float_opt(self.confidence_score)),
        ];
        PyValue::Dict(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    /// `json.dumps(recommendation.dict(), indent=2, default=str)`: the file output.
    pub fn to_pretty(&self) -> String {
        dumps_py(&self.to_py_dict(), Some(2), true)
    }

    /// The JSON `store::save_recommendation` takes (lossy: NaN/Infinity and out-of-range ints become null).
    pub fn to_json(&self) -> Value {
        let f = |v: Option<f64>| py_float_opt(v).to_json();
        json!({
            "recommendation_id": self.recommendation_id,
            "recommendation_timestamp": self.recommendation_timestamp.iso(),
            "status": "pending",
            "priority": self.priority,
            "recommendation_type": self.recommendation_type.as_str(),
            "title": self.title,
            "rationale": self.rationale,
            "config_patch": PyValue::Dict(self.config_patch.clone()).to_json(),
            "expected_effects": PyValue::Dict(self.expected_effects.clone()).to_json(),
            "expected_latency_improvement_percent": f(self.expected_latency_improvement_percent),
            "expected_cost_reduction_percent": f(self.expected_cost_reduction_percent),
            "risk_level": self.risk_level.as_str(),
            "risk_notes": self.risk_notes,
            "migration_sql": self.migration_sql,
            "rollback_sql": self.rollback_sql,
            "model_name": self.model_name,
            "model_version": self.model_version,
            "confidence_score": f(self.confidence_score),
        })
    }
}

/// What `_output_recommendation` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// `database` (the default) or an unknown destination: nothing more to do.
    Nothing,
    /// `file`: written to this path.
    File(PathBuf),
    /// `slack`: only logs "Slack output not implemented yet".
    SlackNotImplemented,
}

/// `QwenArchitect._output_recommendation` for `config.architect.output.destination` (`None` = `database`).
/// The file goes to `<base>/recommendations/recommendation_<id>.json`, `base` standing in for the working directory;
/// like Python's text-mode write, newlines are CRLF on Windows.
pub fn output_recommendation(
    rec: &Recommendation,
    destination: Option<&str>,
    base: &Path,
) -> std::io::Result<Output> {
    match destination.unwrap_or("database") {
        "file" => {
            let dir = base.join("recommendations");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("recommendation_{}.json", rec.recommendation_id));
            let mut text = rec.to_pretty();
            if cfg!(windows) {
                text = text.replace('\n', "\r\n");
            }
            std::fs::write(&path, text)?;
            eprintln!("Recommendation saved to file: {}", path.display());
            Ok(Output::File(path))
        }
        "slack" => {
            eprintln!("Slack output not implemented yet");
            Ok(Output::SlackNotImplemented)
        }
        _ => Ok(Output::Nothing),
    }
}

/// The parts of `config.architect` the flow reads.
pub struct ArchitectSettings {
    /// `config.architect.model.quantization` (recorded as `model_version`).
    pub model_version: String,
    /// `config.architect.analysis.focus_areas`.
    pub focus_areas: Vec<String>,
    /// `config.architect.output.destination`.
    pub destination: Option<String>,
    pub prompt: PromptBuilder,
}

impl Default for ArchitectSettings {
    fn default() -> Self {
        ArchitectSettings {
            model_version: "4bit".into(),
            focus_areas: Vec::new(),
            destination: None,
            prompt: PromptBuilder::default(),
        }
    }
}

/// Inputs to one recommendation (`generate_recommendation`'s arguments, already loaded by the caller).
pub struct Inputs<'a> {
    pub snapshots: &'a [WorkloadSnapshot],
    pub evals: &'a [EvalResult],
    pub schema: Option<&'a Value>,
    pub current_config: Option<&'a Value>,
    /// Stands in for `datetime.utcnow()` (prompt date and recommendation timestamp).
    pub now: Ts,
    /// Stands in for `str(uuid.uuid4())` when the model gives no `recommendation_id`.
    pub default_id: &'a str,
}

pub struct Architect<M: RecommendationModel> {
    pub model: M,
    pub settings: ArchitectSettings,
}

impl<M: RecommendationModel> Architect<M> {
    /// `QwenArchitect.generate_recommendation`: every failure is logged and yields `None`.
    pub fn generate_recommendation(&self, inp: &Inputs) -> Option<Recommendation> {
        if inp.snapshots.is_empty() {
            eprintln!("No workload data available for analysis");
            return None;
        }
        let prompt = self.settings.prompt.build_analysis_prompt(
            inp.snapshots,
            inp.evals,
            inp.schema,
            inp.current_config,
            &self.settings.focus_areas,
            inp.now,
        );
        let fail = |e: &dyn std::fmt::Display| {
            eprintln!("Error generating recommendation: {e}");
            None
        };
        let response = match self.model.generate(&prompt) {
            Ok(r) => r,
            Err(e) => return fail(&e),
        };
        let data = match parse_response(&response) {
            Ok(Some(PyValue::Dict(d))) if !d.is_empty() => d,
            Ok(_) => {
                eprintln!("Failed to parse recommendation from Qwen response");
                return None;
            }
            Err(e) => return fail(&e),
        };
        let name = self.model.model_name();
        match create_recommendation(
            &data,
            inp.default_id,
            inp.now,
            Some(&name),
            Some(&self.settings.model_version),
        ) {
            Ok(r) => Some(r),
            Err(e) => fail(&e),
        }
    }

    /// `QwenArchitect.run`: generate, then `save` (e.g. `store::save_recommendation`; its result is ignored, as in
    /// Python) and output. An output I/O error escapes, as the Python exception would.
    pub fn run(
        &self,
        inp: &Inputs,
        save: impl FnOnce(&Recommendation) -> bool,
        base: &Path,
    ) -> std::io::Result<Option<Recommendation>> {
        let rec = self.generate_recommendation(inp);
        if let Some(r) = &rec {
            save(r);
            output_recommendation(r, self.settings.destination.as_deref(), base)?;
        }
        Ok(rec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Result<String, String>);
    impl RecommendationModel for Fake {
        fn generate(&self, _: &str) -> Result<String, String> {
            self.0.clone()
        }
        fn model_name(&self) -> String {
            "fake".into()
        }
    }

    fn snap() -> WorkloadSnapshot {
        WorkloadSnapshot::from_json(&json!({
            "snapshot_timestamp": "2026-01-01T00:00:00", "window_start": "2026-01-01T00:00:00",
            "window_end": "2026-01-01T01:00:00", "query_fingerprint": "select ?",
        }))
        .unwrap()
    }

    fn run(
        model: Result<String, String>,
        snaps: &[WorkloadSnapshot],
    ) -> (Option<Recommendation>, bool) {
        let a = Architect {
            model: Fake(model),
            settings: ArchitectSettings::default(),
        };
        let now = Ts::from_iso("2026-01-02T03:04:05").unwrap();
        let inp = Inputs {
            snapshots: snaps,
            evals: &[],
            schema: None,
            current_config: None,
            now,
            default_id: "id-1",
        };
        let mut saved = false;
        let dir = std::env::temp_dir();
        let r = a
            .run(
                &inp,
                |_| {
                    saved = true;
                    true
                },
                &dir,
            )
            .unwrap();
        (r, saved)
    }

    #[test]
    fn run_saves_a_generated_recommendation() {
        let (r, saved) = run(Ok("ok {\"title\": \"t\"} done".into()), &[snap()]);
        let r = r.unwrap();
        assert!(saved);
        assert_eq!(r.recommendation_id, "id-1");
        assert_eq!(r.model_name.as_deref(), Some("fake"));
        assert_eq!(r.model_version.as_deref(), Some("4bit"));
        assert_eq!(r.to_json()["recommendation_type"], "config_tuning");
    }

    #[test]
    fn run_yields_none_on_model_error_empty_dict_or_no_data() {
        assert_eq!(run(Err("boom".into()), &[snap()]), (None, false));
        assert_eq!(run(Ok("{}".into()), &[snap()]), (None, false));
        assert_eq!(run(Ok("{\"title\": 1}".into()), &[snap()]), (None, false));
        assert_eq!(run(Ok("{\"title\": \"t\"}".into()), &[]), (None, false));
    }

    #[test]
    fn deep_nesting_is_a_recursion_error_not_a_crash() {
        let s = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        assert_eq!(
            parse_response(&format!("{{\"a\": {s}}}")),
            Err(LoadsError::Recursion)
        );
    }
}
