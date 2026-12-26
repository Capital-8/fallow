//! Report unused `package.json#imports` keys and missing local target files
//! referenced by `package.json#imports` or `package.json#exports`.

use std::path::Path;

use fallow_config::{PackageJson, Severity};
use fallow_types::output_dead_code::{MissingPackageTargetFinding, UnusedPackageImportFinding};
use fallow_types::results::{MissingPackageTarget, UnusedPackageImport};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Map, Value};

use crate::discover::{
    EntryPointSource, LazyTsconfigOutputMap, is_source_index_fallback,
    resolve_entry_path_with_discovered_and_output_map,
};
use crate::plugins::config_parser::lexical_normalize;

use super::DeadCodeDetectorInput;
use super::gitignored_targets::GitignoredTargets;
use super::package_json_utils::{dep_line, read_pkg_json_content};
use super::workspace_index::WorkspaceRootIndex;

/// Find `#...` subpath mappings in `package.json#imports` that no file in the
/// owning package imports.
///
/// Skipped in `--production` mode and when the rule is `off`.
pub(super) fn run_unused_package_import_detector(
    input: DeadCodeDetectorInput<'_>,
) -> Vec<UnusedPackageImportFinding> {
    let config = input.config;
    if config.production() || config.rules.unused_package_imports == Severity::Off {
        return Vec::new();
    }

    let package_dirs = collect_package_dirs(&config.root, input.workspaces);
    let package_index = WorkspaceRootIndex::from_roots(package_dirs.iter().copied());
    let imports_by_package =
        collect_hash_specifiers_by_package(input.resolved_modules, &package_index);

    let mut findings = Vec::new();
    for pkg_dir in package_dirs {
        let Some(pkg) = load_package_json(pkg_dir, &config.root, input.pkg) else {
            continue;
        };
        let Some(imports_obj) = pkg.imports.as_ref().and_then(Value::as_object) else {
            continue;
        };

        let used_keys = collect_used_import_keys(
            imports_obj,
            imports_by_package.get(pkg_dir).map(Vec::as_slice),
        );
        let manifest_path = pkg_dir.join("package.json");
        let manifest_content = read_pkg_json_content(&manifest_path);
        let package_name = resolve_package_name(pkg_dir, &pkg);

        for (key, value) in imports_obj {
            if !key.starts_with('#')
                || value.is_null()
                || matches!(value, Value::Bool(false))
                || used_keys.contains(key.as_str())
            {
                continue;
            }
            let Some(target) = first_target_string(value) else {
                continue;
            };
            let line = dep_line(manifest_content.as_deref(), key, "imports");
            findings.push(UnusedPackageImportFinding::with_actions(
                UnusedPackageImport {
                    path: manifest_path.clone(),
                    package_name: package_name.clone(),
                    specifier: key.clone(),
                    target,
                    line,
                },
            ));
        }
    }

    fallow_types::sort_rows(&mut findings, |a, b| {
        a.import
            .path
            .cmp(&b.import.path)
            .then(a.import.line.cmp(&b.import.line))
            .then(a.import.specifier.cmp(&b.import.specifier))
    });
    findings
}

/// Find local target files referenced by `package.json#imports` or
/// `package.json#exports` that do not exist on disk and map to no source file.
pub(super) fn run_missing_package_target_detector(
    input: DeadCodeDetectorInput<'_>,
) -> Vec<MissingPackageTargetFinding> {
    let config = input.config;
    if config.rules.missing_package_targets == Severity::Off {
        return Vec::new();
    }

    let package_dirs = collect_package_dirs(&config.root, input.workspaces);
    let graph_paths: FxHashSet<&Path> = input
        .graph
        .modules()
        .iter()
        .map(|module| module.path.as_path())
        .collect();
    let mut gitignored = GitignoredTargets::new(&config.root);

    let mut findings = Vec::new();
    for pkg_dir in package_dirs {
        let Some(pkg) = load_package_json(pkg_dir, &config.root, input.pkg) else {
            continue;
        };
        if pkg.imports.is_none() && pkg.exports.is_none() {
            continue;
        }
        check_package_missing_targets(pkg_dir, &pkg, &graph_paths, &mut gitignored, &mut findings);
    }

    fallow_types::sort_rows(&mut findings, |a, b| {
        a.target
            .path
            .cmp(&b.target.path)
            .then(a.target.line.cmp(&b.target.line))
            .then(a.target.field.cmp(&b.target.field))
            .then(a.target.specifier.cmp(&b.target.specifier))
            .then(a.target.target.cmp(&b.target.target))
    });
    findings
}

fn check_package_missing_targets(
    pkg_dir: &Path,
    pkg: &PackageJson,
    graph_paths: &FxHashSet<&Path>,
    gitignored: &mut GitignoredTargets<'_>,
    findings: &mut Vec<MissingPackageTargetFinding>,
) {
    let mut entries: Vec<(&'static str, String, Vec<String>)> = Vec::new();
    if let Some(imports) = pkg.imports.as_ref() {
        for (specifier, targets) in collect_concrete_import_targets(imports) {
            entries.push(("imports", specifier, targets));
        }
    }
    if let Some(exports) = pkg.exports.as_ref() {
        for (specifier, targets) in collect_concrete_export_targets(exports) {
            entries.push(("exports", specifier, targets));
        }
    }
    if entries.is_empty() {
        return;
    }

    let manifest_path = pkg_dir.join("package.json");
    let manifest_content = read_pkg_json_content(&manifest_path);
    let package_name = resolve_package_name(pkg_dir, pkg);
    let canonical_base = dunce::canonicalize(pkg_dir).unwrap_or_else(|_| pkg_dir.to_path_buf());
    let output_map = LazyTsconfigOutputMap::new(pkg_dir);
    let is_discovered = |path: &Path| graph_paths.contains(path);

    for (field, specifier, targets) in entries {
        let entry_source = if field == "exports" {
            EntryPointSource::PackageJsonExports
        } else {
            EntryPointSource::PackageJsonMain
        };
        for target in targets {
            if target_exists_or_is_build_output(
                pkg_dir,
                &canonical_base,
                &target,
                entry_source.clone(),
                &is_discovered,
                &output_map,
                gitignored,
            ) {
                continue;
            }
            let line = entry_line(manifest_content.as_deref(), &specifier, field);
            findings.push(MissingPackageTargetFinding::with_actions(
                MissingPackageTarget {
                    path: manifest_path.clone(),
                    package_name: package_name.clone(),
                    field: field.to_owned(),
                    specifier: specifier.clone(),
                    target,
                    line,
                },
            ));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "each lookup context is borrowed separately to avoid allocation"
)]
fn target_exists_or_is_build_output(
    pkg_dir: &Path,
    canonical_base: &Path,
    target: &str,
    entry_source: EntryPointSource,
    is_discovered: &(dyn Fn(&Path) -> bool + Sync),
    output_map: &LazyTsconfigOutputMap<'_>,
    gitignored: &mut GitignoredTargets<'_>,
) -> bool {
    let rel = target.trim_start_matches("./");
    let candidate = lexical_normalize(&pkg_dir.join(rel));
    if !candidate.starts_with(pkg_dir) {
        return true;
    }
    if candidate.exists() {
        return true;
    }
    if let Some(entry_point) = resolve_entry_path_with_discovered_and_output_map(
        pkg_dir,
        target,
        canonical_base,
        entry_source,
        is_discovered,
        output_map,
    ) && !is_source_index_fallback(pkg_dir, target, canonical_base, &entry_point.path)
    {
        return true;
    }
    gitignored.ignores_missing_paths(&[candidate])
}

fn collect_package_dirs<'a>(
    root: &'a Path,
    workspaces: &'a [fallow_config::WorkspaceInfo],
) -> Vec<&'a Path> {
    let mut dirs: Vec<&Path> = workspaces.iter().map(|ws| ws.root.as_path()).collect();
    dirs.push(root);
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

fn load_package_json<'a>(
    pkg_dir: &Path,
    root: &Path,
    root_pkg: Option<&'a PackageJson>,
) -> Option<std::borrow::Cow<'a, PackageJson>> {
    if pkg_dir == root
        && let Some(pkg) = root_pkg
    {
        return Some(std::borrow::Cow::Borrowed(pkg));
    }
    fallow_config::load_dir_package_json(pkg_dir).map(std::borrow::Cow::Owned)
}

fn resolve_package_name(pkg_dir: &Path, pkg: &PackageJson) -> String {
    pkg.name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            pkg_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "package".to_owned())
}

fn collect_hash_specifiers_by_package<'a>(
    resolved_modules: &'a [crate::resolve::ResolvedModule],
    package_index: &WorkspaceRootIndex<'a>,
) -> FxHashMap<&'a Path, Vec<&'a str>> {
    let mut by_pkg: FxHashMap<&'a Path, FxHashSet<&'a str>> = FxHashMap::default();
    for resolved in resolved_modules {
        let Some(owner) = package_index.deepest_ancestor(&resolved.path) else {
            continue;
        };
        let sources = resolved
            .resolved_imports
            .iter()
            .map(|imp| imp.info.source.as_str())
            .chain(resolved.re_exports.iter().map(|re| re.info.source.as_str()))
            .chain(
                resolved
                    .resolved_dynamic_imports
                    .iter()
                    .map(|dyn_imp| dyn_imp.info.source.as_str()),
            )
            .chain(
                resolved
                    .resolved_augmentations
                    .iter()
                    .map(|aug| aug.info.source.as_str()),
            );
        for source in sources {
            if source.starts_with('#') {
                by_pkg.entry(owner).or_default().insert(source);
            }
        }
    }
    by_pkg
        .into_iter()
        .map(|(pkg, specs)| (pkg, specs.into_iter().collect()))
        .collect()
}

fn collect_used_import_keys<'a>(
    imports_obj: &'a Map<String, Value>,
    specifiers: Option<&[&str]>,
) -> FxHashSet<&'a str> {
    let mut used = FxHashSet::default();
    let Some(specifiers) = specifiers else {
        return used;
    };
    for &specifier in specifiers {
        if let Some(matched) = match_imports_key(imports_obj, specifier) {
            used.insert(matched);
        }
    }
    used
}

/// Match a `#...` specifier against `package.json#imports` using Node.js
/// precedence: exact key match beats wildcard patterns, and among wildcard
/// patterns the longest prefix before `*` (then longest pattern) wins.
fn match_imports_key<'a>(imports_obj: &'a Map<String, Value>, specifier: &str) -> Option<&'a str> {
    if let Some((key, _)) = imports_obj.get_key_value(specifier) {
        return Some(key.as_str());
    }
    imports_obj
        .keys()
        .filter(|pattern| pattern_matches(pattern, specifier))
        .max_by_key(|pattern| pattern_specificity(pattern))
        .map(String::as_str)
}

fn pattern_matches(pattern: &str, specifier: &str) -> bool {
    let Some(star) = pattern.find('*') else {
        return false;
    };
    if pattern[star + 1..].contains('*') {
        return false;
    }
    let prefix = &pattern[..star];
    let suffix = &pattern[star + 1..];
    specifier
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .is_some()
}

fn pattern_specificity(pattern: &str) -> (usize, usize) {
    let star = pattern.find('*').unwrap_or(pattern.len());
    (star, pattern.len())
}

fn first_target_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(items) => items.iter().find_map(first_target_string),
        Value::Object(map) => map.values().find_map(first_target_string),
        _ => None,
    }
}

fn collect_concrete_import_targets(imports: &Value) -> Vec<(String, Vec<String>)> {
    let Some(map) = imports.as_object() else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (key, value) in map {
        if !key.starts_with('#')
            || key.contains('*')
            || value.is_null()
            || matches!(value, Value::Bool(false))
        {
            continue;
        }
        let mut targets = Vec::new();
        collect_local_target_strings(value, &mut targets);
        if !targets.is_empty() {
            entries.push((key.clone(), targets));
        }
    }
    entries
}

fn collect_concrete_export_targets(exports: &Value) -> Vec<(String, Vec<String>)> {
    let mut entries = Vec::new();
    match exports {
        Value::String(target) => {
            if target.starts_with("./") && !target.contains('*') {
                entries.push((".".to_owned(), vec![target.clone()]));
            }
        }
        Value::Object(map) => {
            if map.keys().any(|key| key.starts_with('.')) {
                for (key, value) in map {
                    if !key.starts_with('.')
                        || key == "./package.json"
                        || key.contains('*')
                        || value.is_null()
                        || matches!(value, Value::Bool(false))
                    {
                        continue;
                    }
                    let mut targets = Vec::new();
                    collect_local_target_strings(value, &mut targets);
                    if !targets.is_empty() {
                        entries.push((key.clone(), targets));
                    }
                }
            } else {
                let mut targets = Vec::new();
                collect_local_target_strings(exports, &mut targets);
                if !targets.is_empty() {
                    entries.push((".".to_owned(), targets));
                }
            }
        }
        _ => {}
    }
    entries
}

fn collect_local_target_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if s.starts_with("./") && !s.contains('*') && !out.contains(s) {
                out.push(s.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_local_target_strings(item, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                collect_local_target_strings(val, out);
            }
        }
        _ => {}
    }
}

fn entry_line(content: Option<&str>, specifier: &str, field: &str) -> u32 {
    let line = dep_line(content, specifier, field);
    if line > 1 || specifier != "." {
        return line;
    }
    // Shorthand `"exports": "./missing.js"` or `"exports": { "import": ... }`
    // has no `"."` key; fall back to the line of the top-level `"exports"` key.
    let Some(text) = content else {
        return 1;
    };
    let needle = format!("\"{field}\"");
    for (idx, row) in text.lines().enumerate() {
        if row.contains(&needle) {
            return u32::try_from(idx + 1).unwrap_or(1);
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        collect_concrete_export_targets, collect_concrete_import_targets, match_imports_key,
    };

    #[test]
    fn match_imports_key_prefers_exact_then_most_specific_wildcard() {
        let imports = json!({
            "#utils": "./src/utils/index.ts",
            "#utils/*": "./src/utils/*.ts",
            "#utils/internal/*": "./src/utils/internal/*.ts"
        });
        let map = imports.as_object().expect("imports object");
        assert_eq!(match_imports_key(map, "#utils"), Some("#utils"));
        assert_eq!(match_imports_key(map, "#utils/math"), Some("#utils/*"));
        assert_eq!(
            match_imports_key(map, "#utils/internal/secret"),
            Some("#utils/internal/*")
        );
        assert_eq!(match_imports_key(map, "#other"), None);
    }

    #[test]
    fn collect_concrete_import_targets_skips_wildcards_null_and_bare_packages() {
        let imports = json!({
            "#local": "./src/local.ts",
            "#cond": { "node": "./src/node.ts", "default": "fallback-pkg" },
            "#wild/*": "./src/wild/*.ts",
            "#blocked": null
        });
        let entries = collect_concrete_import_targets(&imports);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "#local");
        assert_eq!(entries[0].1, vec!["./src/local.ts".to_owned()]);
        assert_eq!(entries[1].0, "#cond");
        assert_eq!(entries[1].1, vec!["./src/node.ts".to_owned()]);
    }

    #[test]
    fn collect_concrete_export_targets_handles_shorthand_and_subpaths() {
        let shorthand = json!("./src/index.ts");
        assert_eq!(
            collect_concrete_export_targets(&shorthand),
            vec![(".".to_owned(), vec!["./src/index.ts".to_owned()])]
        );

        let subpaths = json!({
            ".": { "types": "./dist/index.d.ts", "import": "./dist/index.js" },
            "./sub": "./src/sub.ts",
            "./wild/*": "./src/wild/*.ts",
            "./internal": null,
            "./package.json": "./package.json"
        });
        let entries = collect_concrete_export_targets(&subpaths);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, ".");
        assert_eq!(
            entries[0].1,
            vec!["./dist/index.d.ts".to_owned(), "./dist/index.js".to_owned()]
        );
        assert_eq!(entries[1].0, "./sub");
        assert_eq!(entries[1].1, vec!["./src/sub.ts".to_owned()]);
    }
}
