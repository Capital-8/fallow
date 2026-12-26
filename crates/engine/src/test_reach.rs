//! Static test-to-production reach computation for test cost and protection analysis.

use std::collections::VecDeque;
use std::path::Path;

use fallow_config::ResolvedConfig;
use fallow_types::discover::FileId;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::core_backend::TestSideMatcher;
use crate::module_graph::RetainedModuleGraph;

/// Compute the sorted, deduplicated repo-relative production files transitively
/// reachable from each requested test file via runtime, static, or dynamic
/// imports in `graph`.
///
/// The test-side versus production boundary matches the `no-production-reach`
/// detector: a file is a production module when its path does not match a
/// test-side exclude pattern and it is either runtime-reachable or not named
/// as a test helper, setup, or mock file.
#[must_use]
pub fn compute_reached_production_files(
    config: &ResolvedConfig,
    graph: &RetainedModuleGraph,
    test_files: &[String],
) -> FxHashMap<String, Vec<String>> {
    let module_graph = graph.as_graph();
    let matcher = TestSideMatcher::with_support_reach(config, module_graph);
    let modules = module_graph.modules();

    let mut path_to_id: FxHashMap<String, FileId> = FxHashMap::default();
    let mut id_to_rel_path: Vec<String> = Vec::with_capacity(modules.len());
    let mut is_production: Vec<bool> = Vec::with_capacity(modules.len());

    for module in modules {
        let rel = repo_relative_posix(&config.root, &module.path);
        path_to_id.insert(rel.clone(), module.file_id);
        id_to_rel_path.push(rel);
        let prod = !matcher.is_test_side_path(module)
            && (module.is_runtime_reachable() || !is_test_support_file_name(&module.path));
        is_production.push(prod);
    }

    let mut result: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for test_file in test_files {
        let Some(&start_id) = path_to_id.get(test_file) else {
            continue;
        };
        let reached = collect_reachable_production_files(
            module_graph,
            start_id,
            &is_production,
            &id_to_rel_path,
        );
        result.insert(test_file.clone(), reached);
    }
    result
}

fn collect_reachable_production_files(
    module_graph: &fallow_graph::graph::ModuleGraph,
    start_id: FileId,
    is_production: &[bool],
    id_to_rel_path: &[String],
) -> Vec<String> {
    let mut visited: FxHashSet<FileId> = FxHashSet::default();
    let mut queue: VecDeque<FileId> = VecDeque::new();
    let mut reached: Vec<String> = Vec::new();

    visited.insert(start_id);
    queue.push_back(start_id);

    while let Some(current) = queue.pop_front() {
        for target in module_graph.test_runtime_edges_for(current) {
            if !visited.insert(target) {
                continue;
            }
            let idx = target.0 as usize;
            if is_production.get(idx).copied().unwrap_or(false)
                && let Some(path) = id_to_rel_path.get(idx)
            {
                reached.push(path.clone());
            }
            queue.push_back(target);
        }
    }

    reached.sort();
    reached.dedup();
    reached
}

fn repo_relative_posix(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// Names of test helper, setup, and mock files that live alongside source
/// files when they are not reachable from runtime entry points.
fn is_test_support_file_name(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = stem.to_ascii_lowercase();
    lower.contains("test-helper")
        || lower.contains("test_helper")
        || lower.contains("testhelper")
        || lower.contains("test-util")
        || lower.contains("test_util")
        || lower.contains("testutil")
        || lower.contains("test-setup")
        || lower.contains("test_setup")
        || lower.contains("setuptests")
        || lower.contains("setup-tests")
        || lower.contains("setup_tests")
        || Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mock") || ext.eq_ignore_ascii_case("stub"))
}
