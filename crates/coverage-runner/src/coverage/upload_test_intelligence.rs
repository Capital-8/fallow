//! `fallow coverage upload-test-intelligence` - upload test timings, static
//! production reach, and optional mutation outcomes to Fallow Cloud.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fallow_config::OutputFormat;
use fallow_engine::programmatic::{DeadCodeRetention, SessionDeadCode, run_dead_code};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::coverage::RunContext;
use crate::coverage::test_timings::{self, ParsedTestTiming};
use crate::coverage::upload_common::{
    self, UploadError, display_endpoint_url, format_count, to_posix_string,
};
use crate::report::colorize::Colorize as _;

const LOG_PREFIX: &str = "fallow coverage upload-test-intelligence";

/// Server batch and field limits enforced before upload.
const MAX_TEST_FILES: usize = 20_000;
const MAX_TOTAL_REACH_EDGES: usize = 200_000;
const MAX_TESTS_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_TEST_FILE_LEN: usize = 1024;
const MAX_DURATION_MS: f64 = 86_400_000.0;
const MAX_REACHED_FILES_PER_TEST: usize = 2_000;
const MAX_REACHED_FUNCTIONS_PER_TEST: usize = 5_000;
const MAX_FUNCTION_NAME_LEN: usize = 512;

/// Arguments for `fallow coverage upload-test-intelligence`.
#[derive(Clone, Default)]
pub struct UploadTestIntelligenceArgs {
    /// Path to CI test timing output (Vitest/Jest JSON, JUnit XML, or generic JSON).
    pub timings: PathBuf,
    /// Optional path to `fallow mutation --format json` output.
    pub mutation_report: Option<PathBuf>,
    /// Explicit API key. Overrides `$FALLOW_API_KEY`.
    pub api_key: Option<String>,
    /// Explicit API endpoint base. Overrides `$FALLOW_API_ENDPOINT` and `$FALLOW_API_URL`.
    pub api_endpoint: Option<String>,
    /// Explicit repository identifier (`owner/repo`).
    pub repo: Option<String>,
    /// Explicit git commit SHA. Defaults to `git rev-parse HEAD`.
    pub commit_sha: Option<String>,
    /// Proceed even when the working tree has uncommitted changes.
    pub allow_dirty: bool,
    /// Print what would be uploaded without making any network request.
    pub dry_run: bool,
    /// Report transient transport and server errors as warnings and exit 0.
    pub ignore_upload_errors: bool,
}

impl fmt::Debug for UploadTestIntelligenceArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadTestIntelligenceArgs")
            .field("timings", &self.timings)
            .field("mutation_report", &self.mutation_report)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("api_endpoint", &self.api_endpoint)
            .field("repo", &self.repo)
            .field("commit_sha", &self.commit_sha)
            .field("allow_dirty", &self.allow_dirty)
            .field("dry_run", &self.dry_run)
            .field("ignore_upload_errors", &self.ignore_upload_errors)
            .finish()
    }
}

/// Wire payload entry for one test file.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct TestIntelligenceEntry {
    #[serde(rename = "testFile")]
    test_file: String,
    #[serde(rename = "durationMs")]
    duration_ms: f64,
    #[serde(rename = "testCount", skip_serializing_if = "Option::is_none")]
    test_count: Option<u64>,
    #[serde(rename = "reachedProductionFiles")]
    reached_production_files: Vec<String>,
    #[serde(
        rename = "reachedProductionFunctions",
        skip_serializing_if = "Option::is_none"
    )]
    reached_production_functions: Option<Vec<String>>,
    #[serde(rename = "mutantsKilled", skip_serializing_if = "Option::is_none")]
    mutants_killed: Option<u64>,
    #[serde(rename = "mutantsSurvived", skip_serializing_if = "Option::is_none")]
    mutants_survived: Option<u64>,
    #[serde(rename = "mutantsTotal", skip_serializing_if = "Option::is_none")]
    mutants_total: Option<u64>,
}

#[derive(Debug, Serialize)]
struct TestIntelligenceRequest<'a> {
    #[serde(rename = "gitSha")]
    git_sha: &'a str,
    tests: &'a [TestIntelligenceEntry],
}

#[derive(Debug, Deserialize, Serialize)]
struct TestIntelligenceResponseData {
    #[serde(rename = "gitSha")]
    git_sha: String,
    #[serde(rename = "testCount")]
    test_count: u64,
    #[serde(rename = "totalDurationMs")]
    total_duration_ms: f64,
}

#[derive(Debug, Deserialize, Serialize)]
struct TestIntelligenceResponseEnvelope {
    data: TestIntelligenceResponseData,
}

/// Dispatch `fallow coverage upload-test-intelligence`.
pub fn run(args: &UploadTestIntelligenceArgs, ctx: &RunContext<'_>) -> ExitCode {
    match run_inner(args, ctx, &|| ctx.upload_test_intelligence_run()) {
        Ok(code) => code,
        Err(err) => err.into_exit(LOG_PREFIX, args.ignore_upload_errors),
    }
}

fn run_inner(
    args: &UploadTestIntelligenceArgs,
    ctx: &RunContext<'_>,
    resolve: upload_common::UploadRun<'_>,
) -> Result<ExitCode, UploadError> {
    let repo = resolve_repo_id(args.repo.as_deref(), ctx.root).map_err(UploadError::Validation)?;
    let git_sha = upload_common::resolve_git_sha(args.commit_sha.as_deref(), ctx.root)
        .map_err(UploadError::Validation)?;
    let endpoint_override = resolve_endpoint_override(args.api_endpoint.as_deref());

    upload_common::enforce_clean_worktree(
        LOG_PREFIX,
        "upload-test-intelligence",
        "the test reach graph comes",
        upload_common::WorktreeFlags {
            dry_run: args.dry_run,
            allow_dirty: args.allow_dirty,
            explicit_git_sha: args.commit_sha.is_some(),
        },
        ctx.root,
    )?;

    let timings = test_timings::parse_timings_file(&args.timings, ctx.root)
        .map_err(UploadError::Validation)?;
    let test_files: Vec<String> = timings.iter().map(|t| t.test_file.clone()).collect();

    let run = resolve().map_err(UploadError::Validation)?;
    let reach_map = compute_reach_map(&run, &test_files)?;

    let mutation_index = match args.mutation_report.as_deref() {
        Some(path) => Some(load_mutation_index(path, ctx.root)?),
        None => None,
    };

    let entries = build_entries(timings, &reach_map, mutation_index.as_ref());
    validate_entries(&entries)?;

    let payload = TestIntelligenceRequest {
        git_sha: &git_sha,
        tests: &entries,
    };

    if args.dry_run {
        return Ok(emit_dry_run(
            ctx,
            &repo,
            &git_sha,
            endpoint_override.as_deref(),
            &payload,
        ));
    }

    let api_key =
        upload_common::resolve_api_key(args.api_key.as_deref()).map_err(UploadError::Validation)?;
    let response = upload(
        &repo,
        endpoint_override.as_deref(),
        &api_key,
        &payload,
        ctx.output,
    )?;
    if matches!(ctx.output, OutputFormat::Json) {
        return Ok(crate::report::emit_report_json(
            serde_json::to_value(&response)
                .map_err(|err| UploadError::ServerError(format!("serialize response: {err}")))?,
            "test intelligence upload JSON",
            ctx.json_style,
        ));
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_repo_id(explicit: Option<&str>, root: &Path) -> Result<String, String> {
    if explicit.is_some() {
        return upload_common::resolve_project_id(explicit, root);
    }
    if let Ok(fallow_repo) = std::env::var("FALLOW_REPO") {
        let trimmed = fallow_repo.trim();
        if !trimmed.is_empty() {
            return upload_common::resolve_project_id(Some(trimmed), root);
        }
    }
    upload_common::resolve_project_id(None, root)
}

pub(super) fn resolve_endpoint_override(explicit: Option<&str>) -> Option<String> {
    if let Some(val) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(val.to_owned());
    }
    std::env::var("FALLOW_API_ENDPOINT")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn compute_reach_map(
    run: &fallow_engine::resolved_run::ResolvedRun,
    test_files: &[String],
) -> Result<FxHashMap<String, Vec<String>>, UploadError> {
    if test_files.is_empty() {
        return Ok(FxHashMap::default());
    }
    let dead_code = upload_common::dead_code(run)?;
    let config = dead_code.config().clone();
    let session = dead_code.open_session();
    let artifacts = run_dead_code(SessionDeadCode {
        session: &session,
        retention: DeadCodeRetention::Graph,
    })
    .map_err(|err| UploadError::Validation(format!("static graph analysis failed: {err}")))?;
    let Some(graph) = artifacts.graph.as_ref() else {
        return Err(UploadError::Validation(
            "static analysis did not retain the module graph".to_owned(),
        ));
    };
    Ok(fallow_engine::test_reach::compute_reached_production_files(
        &config, graph, test_files,
    ))
}

/// Aggregated mutation outcomes for a single test file or production file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MutationCounts {
    killed: u64,
    survived: u64,
    total: u64,
}

impl MutationCounts {
    fn add_assign(&mut self, other: Self) {
        self.killed = self.killed.saturating_add(other.killed);
        self.survived = self.survived.saturating_add(other.survived);
        self.total = self.total.saturating_add(other.total);
    }
}

/// Indexed mutation outcomes keyed both by direct test file attribution and by
/// mutated production file path.
#[derive(Debug, Default)]
struct MutationIndex {
    by_test_file: FxHashMap<String, MutationCounts>,
    by_prod_file: FxHashMap<String, MutationCounts>,
}

#[derive(Debug, Deserialize)]
struct RawMutationReport {
    #[serde(default)]
    mutants: Vec<RawMutant>,
}

#[derive(Debug, Deserialize)]
struct RawMutant {
    file: String,
    status: String,
    #[serde(default)]
    killed_by: Option<String>,
    #[serde(default)]
    killing_tests: Vec<String>,
    #[serde(default)]
    covering_tests: Vec<String>,
}

fn load_mutation_index(path: &Path, root: &Path) -> Result<MutationIndex, UploadError> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        UploadError::Validation(format!(
            "failed to read mutation report {}: {err}",
            path.display()
        ))
    })?;
    parse_mutation_index(&raw, root).map_err(UploadError::Validation)
}

fn parse_mutation_index(content: &str, root: &Path) -> Result<MutationIndex, String> {
    let report: RawMutationReport = serde_json::from_str(content)
        .map_err(|err| format!("failed to parse mutation report JSON: {err}"))?;
    let mut index = MutationIndex::default();

    for mutant in &report.mutants {
        let Some(outcome) = classify_mutant_status(&mutant.status) else {
            continue;
        };
        let prod_file = normalize_repo_path(&mutant.file, root);
        let prod_counts = index.by_prod_file.entry(prod_file).or_default();
        prod_counts.total += 1;
        match outcome {
            ScoredOutcome::Killed => prod_counts.killed += 1,
            ScoredOutcome::Survived => prod_counts.survived += 1,
        }
        record_direct_test_attribution(mutant, outcome, root, &mut index.by_test_file);
    }

    Ok(index)
}

#[derive(Clone, Copy)]
enum ScoredOutcome {
    Killed,
    Survived,
}

fn classify_mutant_status(status: &str) -> Option<ScoredOutcome> {
    match status {
        "killed" | "timeout" => Some(ScoredOutcome::Killed),
        "survived" | "no_coverage" => Some(ScoredOutcome::Survived),
        _ => None,
    }
}

fn record_direct_test_attribution(
    mutant: &RawMutant,
    outcome: ScoredOutcome,
    root: &Path,
    by_test_file: &mut FxHashMap<String, MutationCounts>,
) {
    let mut killers: FxHashSet<String> = FxHashSet::default();
    if let Some(kb) = mutant.killed_by.as_deref()
        && let Some(file) = extract_test_file_from_id(kb, root)
    {
        killers.insert(file);
    }
    for kt in &mutant.killing_tests {
        if let Some(file) = extract_test_file_from_id(kt, root) {
            killers.insert(file);
        }
    }

    let mut covered: FxHashSet<String> = FxHashSet::default();
    for ct in &mutant.covering_tests {
        if let Some(file) = extract_test_file_from_id(ct, root) {
            covered.insert(file);
        }
    }
    covered.extend(killers.iter().cloned());

    for test_file in covered {
        let counts = by_test_file.entry(test_file.clone()).or_default();
        counts.total += 1;
        let is_killer = killers.contains(&test_file)
            || (matches!(outcome, ScoredOutcome::Killed) && mutant.status == "timeout");
        if is_killer {
            counts.killed += 1;
        } else if matches!(outcome, ScoredOutcome::Survived) {
            counts.survived += 1;
        }
    }
}

/// Extract a repo-relative test file path from a mutation runner test ID such
/// as `src/foo.test.ts::suite > test name` or `src/foo.test.ts > test name`.
fn extract_test_file_from_id(test_id: &str, root: &Path) -> Option<String> {
    let trimmed = test_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed
        .split_once("::")
        .map(|(head, _)| head)
        .or_else(|| trimmed.split_once(" > ").map(|(head, _)| head))
        .unwrap_or(trimmed)
        .trim();
    if candidate.is_empty() {
        return None;
    }
    Some(normalize_repo_path(candidate, root))
}

fn normalize_repo_path(raw: &str, root: &Path) -> String {
    let normalized = test_timings::normalize_test_path(raw, root);
    to_posix_string(Path::new(&normalized))
}

fn build_entries(
    timings: Vec<ParsedTestTiming>,
    reach_map: &FxHashMap<String, Vec<String>>,
    mutation_index: Option<&MutationIndex>,
) -> Vec<TestIntelligenceEntry> {
    timings
        .into_iter()
        .map(|timing| {
            let reached = reach_map
                .get(&timing.test_file)
                .cloned()
                .unwrap_or_default();
            let mutation_counts = mutation_index
                .and_then(|idx| resolve_mutation_counts(&timing.test_file, &reached, idx));
            TestIntelligenceEntry {
                test_file: timing.test_file,
                duration_ms: timing.duration_ms,
                test_count: timing.test_count,
                reached_production_files: reached,
                reached_production_functions: timing.reached_production_functions,
                mutants_killed: mutation_counts.map(|c| c.killed),
                mutants_survived: mutation_counts.map(|c| c.survived),
                mutants_total: mutation_counts.map(|c| c.total),
            }
        })
        .collect()
}

fn resolve_mutation_counts(
    test_file: &str,
    reached_files: &[String],
    index: &MutationIndex,
) -> Option<MutationCounts> {
    if let Some(&direct) = index.by_test_file.get(test_file)
        && direct.total > 0
    {
        return Some(direct);
    }
    let mut agg = MutationCounts::default();
    for prod_file in reached_files {
        if let Some(&counts) = index.by_prod_file.get(prod_file) {
            agg.add_assign(counts);
        }
    }
    if agg.total > 0 { Some(agg) } else { None }
}

fn validate_entries(entries: &[TestIntelligenceEntry]) -> Result<(), UploadError> {
    if entries.len() > MAX_TEST_FILES {
        return Err(UploadError::PayloadTooLarge(format!(
            "test intelligence has {} test files, exceeds the server limit of {MAX_TEST_FILES}",
            entries.len()
        )));
    }

    let mut seen_files: FxHashSet<&str> = FxHashSet::default();
    let mut total_reach_edges: usize = 0;

    for entry in entries {
        validate_single_entry(entry, &mut seen_files)?;
        total_reach_edges = total_reach_edges
            .saturating_add(entry.reached_production_files.len())
            .saturating_add(
                entry
                    .reached_production_functions
                    .as_ref()
                    .map_or(0, Vec::len),
            );
    }

    if total_reach_edges > MAX_TOTAL_REACH_EDGES {
        return Err(UploadError::PayloadTooLarge(format!(
            "test intelligence has {total_reach_edges} total reach edges, exceeds the server limit of {MAX_TOTAL_REACH_EDGES}"
        )));
    }

    let serialized_bytes = serde_json::to_vec(entries)
        .map_err(|err| UploadError::Validation(format!("failed to serialize tests: {err}")))?
        .len();
    if serialized_bytes > MAX_TESTS_JSON_BYTES {
        return Err(UploadError::PayloadTooLarge(format!(
            "serialized tests JSON is {serialized_bytes} bytes, exceeds the server limit of {MAX_TESTS_JSON_BYTES} bytes"
        )));
    }

    Ok(())
}

fn validate_single_entry<'a>(
    entry: &'a TestIntelligenceEntry,
    seen_files: &mut FxHashSet<&'a str>,
) -> Result<(), UploadError> {
    validate_test_file_path(&entry.test_file)?;
    if !seen_files.insert(&entry.test_file) {
        return Err(UploadError::Validation(format!(
            "duplicate testFile in upload: {}",
            entry.test_file
        )));
    }
    if !entry.duration_ms.is_finite()
        || entry.duration_ms < 0.0
        || entry.duration_ms > MAX_DURATION_MS
    {
        return Err(UploadError::Validation(format!(
            "durationMs for {} must be between 0 and {MAX_DURATION_MS}, got {}",
            entry.test_file, entry.duration_ms
        )));
    }
    if entry.reached_production_files.len() > MAX_REACHED_FILES_PER_TEST {
        return Err(UploadError::PayloadTooLarge(format!(
            "{} reaches {} production files, exceeds the per-test limit of {MAX_REACHED_FILES_PER_TEST}",
            entry.test_file,
            entry.reached_production_files.len()
        )));
    }
    if let Some(funcs) = entry.reached_production_functions.as_ref() {
        if funcs.len() > MAX_REACHED_FUNCTIONS_PER_TEST {
            return Err(UploadError::PayloadTooLarge(format!(
                "{} reaches {} production functions, exceeds the per-test limit of {MAX_REACHED_FUNCTIONS_PER_TEST}",
                entry.test_file,
                funcs.len()
            )));
        }
        for func in funcs {
            if func.is_empty() || func.len() > MAX_FUNCTION_NAME_LEN {
                return Err(UploadError::Validation(format!(
                    "reachedProductionFunctions entry for {} must be 1..={MAX_FUNCTION_NAME_LEN} chars",
                    entry.test_file
                )));
            }
        }
    }
    validate_mutation_fields(entry)?;
    Ok(())
}

fn validate_test_file_path(path: &str) -> Result<(), UploadError> {
    if path.is_empty() || path.len() > MAX_TEST_FILE_LEN {
        return Err(UploadError::Validation(format!(
            "testFile must be 1..={MAX_TEST_FILE_LEN} chars, got length {}",
            path.len()
        )));
    }
    if path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return Err(UploadError::Validation(format!(
            "testFile '{path}' contains control characters"
        )));
    }
    Ok(())
}

fn validate_mutation_fields(entry: &TestIntelligenceEntry) -> Result<(), UploadError> {
    if let (Some(killed), Some(survived), Some(total)) = (
        entry.mutants_killed,
        entry.mutants_survived,
        entry.mutants_total,
    ) && killed.saturating_add(survived) > total
    {
        return Err(UploadError::Validation(format!(
            "mutation counts for {} are invalid: killed ({killed}) + survived ({survived}) > total ({total})",
            entry.test_file
        )));
    }
    Ok(())
}

fn upload(
    repo: &str,
    endpoint_override: Option<&str>,
    api_key: &str,
    payload: &TestIntelligenceRequest<'_>,
    output: OutputFormat,
) -> Result<TestIntelligenceResponseEnvelope, UploadError> {
    let url = upload_common::endpoint_url(endpoint_override, repo, "test-intelligence");
    if !matches!(output, OutputFormat::Json) {
        fallow_output::stdoutln!(
            "{LOG_PREFIX}: uploading {} tests for {repo} @ {}",
            format_count(payload.tests.len()),
            payload.git_sha,
        );
    }

    let response: TestIntelligenceResponseEnvelope = upload_common::upload(
        upload_common::UploadKind::TestIntelligence,
        &url,
        api_key,
        payload,
        None,
        classify_upload_error,
    )?;

    if !matches!(output, OutputFormat::Json) {
        let count = usize::try_from(response.data.test_count).unwrap_or(usize::MAX);
        fallow_output::stdoutln!(
            "{LOG_PREFIX}: {} · {} tests stored ({:.1} ms total) @ {}",
            "ok".green().bold(),
            format_count(count),
            response.data.total_duration_ms,
            response.data.git_sha,
        );
        fallow_output::stdoutln!(
            "  -> Test intelligence stored. View the dashboard: {}",
            upload_common::dashboard_repo_url(repo)
        );
    }
    Ok(response)
}

fn classify_upload_error(
    status: u16,
    _code: Option<&str>,
    message: String,
) -> Result<(), UploadError> {
    match status {
        413 => Err(UploadError::PayloadTooLarge(message)),
        400 => Err(UploadError::Validation(message)),
        401 | 403 => Err(UploadError::AuthRejected(message)),
        _ if upload_common::is_transient_status(status) => Err(UploadError::ServerError(message)),
        _ => Err(UploadError::Validation(message)),
    }
}

fn emit_dry_run(
    ctx: &RunContext<'_>,
    repo: &str,
    git_sha: &str,
    endpoint_override: Option<&str>,
    payload: &TestIntelligenceRequest<'_>,
) -> ExitCode {
    if matches!(ctx.output, OutputFormat::Json) {
        return match serde_json::to_value(payload) {
            Ok(val) => crate::report::emit_report_json(
                val,
                "test intelligence dry-run JSON",
                ctx.json_style,
            ),
            Err(err) => {
                errln!(
                    "{LOG_PREFIX}: {}: failed to serialize JSON: {err}",
                    "error".red().bold()
                );
                ExitCode::from(10)
            }
        };
    }

    let decoded_url = display_endpoint_url(endpoint_override, repo, "test-intelligence");
    let total_duration_ms: f64 = payload.tests.iter().map(|t| t.duration_ms).sum();
    let total_reach: usize = payload
        .tests
        .iter()
        .map(|t| t.reached_production_files.len())
        .sum();
    let with_mutation = payload
        .tests
        .iter()
        .filter(|t| t.mutants_total.is_some())
        .count();

    fallow_output::stdoutln!("{LOG_PREFIX} {}", "(dry run)".bright_black());
    fallow_output::stdoutln!("  repo:           {repo}");
    fallow_output::stdoutln!("  git-sha:        {git_sha}");
    fallow_output::stdoutln!("  tests:          {}", format_count(payload.tests.len()));
    fallow_output::stdoutln!("  total-duration: {total_duration_ms:.1} ms");
    fallow_output::stdoutln!("  reach-edges:    {}", format_count(total_reach));
    fallow_output::stdoutln!("  with-mutation:  {}", format_count(with_mutation));
    fallow_output::stdoutln!("  endpoint:       {decoded_url}");
    fallow_output::stdoutln!("");

    let shown = payload.tests.len().min(5);
    fallow_output::stdoutln!(
        "first {shown} of {} tests:",
        format_count(payload.tests.len())
    );
    for entry in payload.tests.iter().take(shown) {
        fallow_output::stdoutln!(
            "  {}  {:.1} ms  ({} prod files)",
            entry.test_file,
            entry.duration_ms,
            entry.reached_production_files.len()
        );
    }
    if payload.tests.len() > shown {
        fallow_output::stdoutln!(
            "  ... and {} more",
            format_count(payload.tests.len().saturating_sub(shown))
        );
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(test_file: &str, duration_ms: f64) -> TestIntelligenceEntry {
        TestIntelligenceEntry {
            test_file: test_file.to_owned(),
            duration_ms,
            test_count: Some(3),
            reached_production_files: vec!["src/a.ts".to_owned()],
            reached_production_functions: None,
            mutants_killed: None,
            mutants_survived: None,
            mutants_total: None,
        }
    }

    #[test]
    fn debug_masks_api_key() {
        let args = UploadTestIntelligenceArgs {
            api_key: Some("fallow_live_super_secret".to_owned()),
            ..UploadTestIntelligenceArgs::default()
        };
        let rendered = format!("{args:?}");
        assert!(!rendered.contains("fallow_live_super_secret"));
        assert!(rendered.contains("api_key: Some(\"***\")"));
    }

    #[test]
    fn mutation_join_uses_direct_attribution_and_falls_back_to_reached_files() {
        let root = Path::new("/repo");
        let report_json = r#"{
            "mutants": [
                {
                    "file": "src/a.ts",
                    "status": "killed",
                    "killed_by": "src/direct.test.ts::adds numbers",
                    "killing_tests": ["src/direct.test.ts::adds numbers"],
                    "covering_tests": ["src/direct.test.ts::adds numbers"]
                },
                {
                    "file": "src/a.ts",
                    "status": "survived",
                    "killing_tests": [],
                    "covering_tests": ["src/direct.test.ts::adds numbers"]
                },
                {
                    "file": "src/b.ts",
                    "status": "timeout",
                    "killing_tests": [],
                    "covering_tests": []
                },
                {
                    "file": "src/b.ts",
                    "status": "equivalent",
                    "killing_tests": [],
                    "covering_tests": []
                }
            ]
        }"#;
        let idx = parse_mutation_index(report_json, root).expect("parse mutation report");

        let timings = vec![
            ParsedTestTiming {
                test_file: "src/direct.test.ts".to_owned(),
                duration_ms: 100.0,
                test_count: Some(1),
                reached_production_functions: None,
            },
            ParsedTestTiming {
                test_file: "src/fallback.test.ts".to_owned(),
                duration_ms: 200.0,
                test_count: Some(2),
                reached_production_functions: None,
            },
            ParsedTestTiming {
                test_file: "src/unmutated.test.ts".to_owned(),
                duration_ms: 50.0,
                test_count: Some(1),
                reached_production_functions: None,
            },
        ];
        let mut reach_map = FxHashMap::default();
        reach_map.insert("src/direct.test.ts".to_owned(), vec!["src/a.ts".to_owned()]);
        reach_map.insert(
            "src/fallback.test.ts".to_owned(),
            vec!["src/b.ts".to_owned()],
        );
        reach_map.insert(
            "src/unmutated.test.ts".to_owned(),
            vec!["src/c.ts".to_owned()],
        );

        let entries = build_entries(timings, &reach_map, Some(&idx));
        // Direct attribution for src/direct.test.ts: 1 killed, 1 survived, 2 total.
        assert_eq!(entries[0].mutants_killed, Some(1));
        assert_eq!(entries[0].mutants_survived, Some(1));
        assert_eq!(entries[0].mutants_total, Some(2));
        // Fallback attribution for src/fallback.test.ts: 1 timeout (=killed), 0 survived, 1 total (equivalent skipped).
        assert_eq!(entries[1].mutants_killed, Some(1));
        assert_eq!(entries[1].mutants_survived, Some(0));
        assert_eq!(entries[1].mutants_total, Some(1));
        // Missing mutation data stays None (never collapsed to 0).
        assert_eq!(entries[2].mutants_killed, None);
        assert_eq!(entries[2].mutants_survived, None);
        assert_eq!(entries[2].mutants_total, None);
    }

    #[test]
    fn validate_entries_enforces_field_and_batch_limits() {
        assert!(validate_entries(&[sample_entry("src/a.test.ts", 10.0)]).is_ok());

        // Control char in testFile rejected.
        let bad_ctrl = sample_entry("src/a\x07.test.ts", 10.0);
        assert!(matches!(
            validate_entries(&[bad_ctrl]),
            Err(UploadError::Validation(_))
        ));

        // Out-of-range durationMs rejected.
        let bad_dur = sample_entry("src/a.test.ts", MAX_DURATION_MS + 1.0);
        assert!(matches!(
            validate_entries(&[bad_dur]),
            Err(UploadError::Validation(_))
        ));

        // Duplicate testFile rejected.
        assert!(matches!(
            validate_entries(&[
                sample_entry("src/a.test.ts", 10.0),
                sample_entry("src/a.test.ts", 20.0)
            ]),
            Err(UploadError::Validation(_))
        ));

        // Invalid mutation sum rejected.
        let mut bad_mut = sample_entry("src/a.test.ts", 10.0);
        bad_mut.mutants_killed = Some(5);
        bad_mut.mutants_survived = Some(6);
        bad_mut.mutants_total = Some(10);
        assert!(matches!(
            validate_entries(&[bad_mut]),
            Err(UploadError::Validation(_))
        ));

        // Per-test reached files cap rejected as PayloadTooLarge.
        let mut too_many_files = sample_entry("src/a.test.ts", 10.0);
        too_many_files.reached_production_files = (0..=MAX_REACHED_FILES_PER_TEST)
            .map(|i| format!("src/f{i}.ts"))
            .collect();
        assert!(matches!(
            validate_entries(&[too_many_files]),
            Err(UploadError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn classify_upload_error_maps_statuses() {
        assert!(matches!(
            classify_upload_error(413, None, "too large".to_owned()),
            Err(UploadError::PayloadTooLarge(_))
        ));
        assert!(matches!(
            classify_upload_error(400, None, "bad".to_owned()),
            Err(UploadError::Validation(_))
        ));
        assert!(matches!(
            classify_upload_error(401, None, "unauth".to_owned()),
            Err(UploadError::AuthRejected(_))
        ));
        assert!(matches!(
            classify_upload_error(503, None, "unavailable".to_owned()),
            Err(UploadError::ServerError(_))
        ));
    }
}
