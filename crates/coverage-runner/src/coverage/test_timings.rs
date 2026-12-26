//! Parsers for CI test timing reports (Vitest/Jest JSON, JUnit XML, and generic JSON).

use std::path::Path;

use rustc_hash::FxHashMap;
use serde_json::Value;

/// One normalized test file timing entry extracted from a CI report.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ParsedTestTiming {
    pub test_file: String,
    pub duration_ms: f64,
    pub test_count: Option<u64>,
    pub reached_production_functions: Option<Vec<String>>,
}

/// Read and parse a CI test timing file, normalizing all test file paths to
/// repo-relative forward-slash paths.
pub(super) fn parse_timings_file(
    path: &Path,
    root: &Path,
) -> Result<Vec<ParsedTestTiming>, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read timings file {}: {err}", path.display()))?;
    parse_timings_str(&content, root)
}

/// Parse CI test timings from raw text (Vitest/Jest JSON, JUnit XML, or
/// generic JSON) and normalize paths relative to `root`.
pub(super) fn parse_timings_str(
    content: &str,
    root: &Path,
) -> Result<Vec<ParsedTestTiming>, String> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("timings file is empty".to_owned());
    }
    let raw_entries = if trimmed.starts_with('<') {
        parse_junit_xml(trimmed, root)?
    } else {
        parse_json_timings(trimmed, root)?
    };
    Ok(aggregate_entries(raw_entries))
}

fn aggregate_entries(entries: Vec<ParsedTestTiming>) -> Vec<ParsedTestTiming> {
    let mut merged: FxHashMap<String, ParsedTestTiming> = FxHashMap::default();
    for entry in entries {
        if entry.test_file.is_empty() {
            continue;
        }
        match merged.get_mut(&entry.test_file) {
            Some(existing) => {
                existing.duration_ms += entry.duration_ms;
                existing.test_count = match (existing.test_count, entry.test_count) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if let Some(funcs) = entry.reached_production_functions {
                    let target = existing
                        .reached_production_functions
                        .get_or_insert_with(Vec::new);
                    target.extend(funcs);
                }
            }
            None => {
                merged.insert(entry.test_file.clone(), entry);
            }
        }
    }
    let mut out: Vec<ParsedTestTiming> = merged
        .into_values()
        .map(|mut item| {
            if let Some(funcs) = item.reached_production_functions.as_mut() {
                funcs.sort();
                funcs.dedup();
            }
            item
        })
        .collect();
    out.sort_by(|a, b| a.test_file.cmp(&b.test_file));
    out
}

fn parse_json_timings(content: &str, root: &Path) -> Result<Vec<ParsedTestTiming>, String> {
    let value: Value = serde_json::from_str(content)
        .map_err(|err| format!("failed to parse timings JSON: {err}"))?;
    if let Some(arr) = value.as_array() {
        return parse_generic_array(arr, root);
    }
    if let Some(obj) = value.as_object() {
        if let Some(results) = obj.get("testResults").and_then(Value::as_array) {
            return parse_vitest_jest_results(results, root);
        }
        if let Some(tests) = obj.get("tests").and_then(Value::as_array) {
            return parse_generic_array(tests, root);
        }
    }
    Err(
        "unrecognized timings JSON shape: expected Vitest/Jest JSON (`testResults[]`), \
         generic JSON (`[{ testFile, durationMs }]` or `{ tests: [...] }`), or JUnit XML"
            .to_owned(),
    )
}

fn parse_vitest_jest_results(
    results: &[Value],
    root: &Path,
) -> Result<Vec<ParsedTestTiming>, String> {
    let mut out = Vec::with_capacity(results.len());
    for (idx, item) in results.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("testResults[{idx}] is not a JSON object"))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("testResults[{idx}] is missing string field `name`"))?;
        let duration_ms = extract_vitest_jest_duration(obj);
        let test_count = obj
            .get("assertionResults")
            .and_then(Value::as_array)
            .map(|arr| arr.len() as u64);
        out.push(ParsedTestTiming {
            test_file: normalize_test_path(name, root),
            duration_ms,
            test_count,
            reached_production_functions: None,
        });
    }
    Ok(out)
}

fn extract_vitest_jest_duration(obj: &serde_json::Map<String, Value>) -> f64 {
    if let (Some(start), Some(end)) = (
        obj.get("startTime").and_then(Value::as_f64),
        obj.get("endTime").and_then(Value::as_f64),
    ) && end.is_finite()
        && start.is_finite()
        && end >= start
    {
        return end - start;
    }
    if let Some(runtime) = obj
        .get("perfStats")
        .and_then(|stats| stats.get("runtime"))
        .and_then(Value::as_f64)
        && runtime.is_finite()
        && runtime >= 0.0
    {
        return runtime;
    }
    if let Some(assertions) = obj.get("assertionResults").and_then(Value::as_array) {
        let mut sum = 0.0;
        let mut saw_any = false;
        for assertion in assertions {
            if let Some(dur) = assertion.get("duration").and_then(Value::as_f64)
                && dur.is_finite()
                && dur >= 0.0
            {
                sum += dur;
                saw_any = true;
            }
        }
        if saw_any {
            return sum;
        }
    }
    0.0
}

fn parse_generic_array(items: &[Value], root: &Path) -> Result<Vec<ParsedTestTiming>, String> {
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("tests[{idx}] is not a JSON object"))?;
        let raw_file = obj
            .get("testFile")
            .or_else(|| obj.get("test_file"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("tests[{idx}] is missing string field `testFile`"))?;
        let duration_ms = obj
            .get("durationMs")
            .or_else(|| obj.get("duration_ms"))
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("tests[{idx}] is missing numeric field `durationMs`"))?;
        let test_count = parse_optional_u64(
            obj.get("testCount").or_else(|| obj.get("test_count")),
            &format!("tests[{idx}].testCount"),
        )?;
        let reached_production_functions = parse_optional_string_array(
            obj.get("reachedProductionFunctions")
                .or_else(|| obj.get("reached_production_functions")),
            &format!("tests[{idx}].reachedProductionFunctions"),
        )?;
        out.push(ParsedTestTiming {
            test_file: normalize_test_path(raw_file, root),
            duration_ms,
            test_count,
            reached_production_functions,
        });
    }
    Ok(out)
}

fn parse_optional_u64(val: Option<&Value>, label: &str) -> Result<Option<u64>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{label} must be a non-negative integer")),
    }
}

fn parse_optional_string_array(
    val: Option<&Value>,
    label: &str,
) -> Result<Option<Vec<String>>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("{label} entries must be strings"))?;
                out.push(s.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("{label} must be an array of strings")),
    }
}

/// Active `<testsuite>` context while scanning JUnit XML.
#[derive(Debug, Default)]
struct JunitSuiteContext {
    file: Option<String>,
    time_ms: Option<f64>,
    tests_count: Option<u64>,
    has_testcases: bool,
}

fn parse_junit_xml(content: &str, root: &Path) -> Result<Vec<ParsedTestTiming>, String> {
    let mut entries: Vec<ParsedTestTiming> = Vec::new();
    let mut suite_stack: Vec<JunitSuiteContext> = Vec::new();
    let mut saw_junit_tag = false;
    let bytes = content.as_bytes();
    let mut pos = 0;

    while pos < bytes.len() {
        let Some(lt_rel) = content[pos..].find('<') else {
            break;
        };
        pos += lt_rel;
        if let Some(next_pos) = skip_xml_special(content, pos) {
            pos = next_pos;
            continue;
        }
        let Some((tag_end, tag_inner)) = read_xml_tag(content, pos)? else {
            break;
        };
        pos = tag_end;
        let trimmed = tag_inner.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(close_name) = trimmed.strip_prefix('/') {
            if close_name.trim() == "testsuite"
                && let Some(suite) = suite_stack.pop()
            {
                flush_empty_suite(&suite, root, &mut entries);
            }
            continue;
        }

        let self_closing = trimmed.ends_with('/');
        let body = if self_closing {
            trimmed.trim_end_matches('/').trim()
        } else {
            trimmed
        };
        let (name, attr_str) = split_tag_name(body);
        match name {
            "testsuites" => saw_junit_tag = true,
            "testsuite" => {
                saw_junit_tag = true;
                let attrs = parse_xml_attributes(attr_str);
                let suite = build_suite_context(&attrs)?;
                if self_closing {
                    flush_empty_suite(&suite, root, &mut entries);
                } else {
                    suite_stack.push(suite);
                }
            }
            "testcase" => {
                saw_junit_tag = true;
                let attrs = parse_xml_attributes(attr_str);
                if let Some(top) = suite_stack.last_mut() {
                    top.has_testcases = true;
                }
                if let Some(entry) = build_testcase_entry(&attrs, &suite_stack, root)? {
                    entries.push(entry);
                }
            }
            _ => {}
        }
    }

    while let Some(suite) = suite_stack.pop() {
        flush_empty_suite(&suite, root, &mut entries);
    }

    if !saw_junit_tag {
        return Err(
            "XML timings file does not contain `<testsuites>`, `<testsuite>`, or `<testcase>` elements"
                .to_owned(),
        );
    }
    Ok(entries)
}

fn skip_xml_special(content: &str, pos: usize) -> Option<usize> {
    let rest = &content[pos..];
    if rest.starts_with("<!--") {
        let end = rest.find("-->").map_or(content.len(), |i| pos + i + 3);
        return Some(end);
    }
    if rest.starts_with("<![CDATA[") {
        let end = rest.find("]]>").map_or(content.len(), |i| pos + i + 3);
        return Some(end);
    }
    if rest.starts_with("<?") {
        let end = rest.find("?>").map_or(content.len(), |i| pos + i + 2);
        return Some(end);
    }
    if rest.starts_with("<!") {
        let end = rest.find('>').map_or(content.len(), |i| pos + i + 1);
        return Some(end);
    }
    None
}

fn read_xml_tag(content: &str, start: usize) -> Result<Option<(usize, &str)>, String> {
    let mut quote: Option<u8> = None;
    let bytes = content.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Ok(Some((i + 1, &content[start + 1..i]))),
            Some(_) | None => {}
        }
        i += 1;
    }
    Err("malformed JUnit XML: unterminated tag".to_owned())
}

fn split_tag_name(body: &str) -> (&str, &str) {
    match body.find(|c: char| c.is_ascii_whitespace()) {
        Some(idx) => (&body[..idx], body[idx..].trim()),
        None => (body, ""),
    }
}

fn parse_xml_attributes(input: &str) -> FxHashMap<String, String> {
    let mut attrs = FxHashMap::default();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if name_start == i {
            break;
        }
        let name = &input[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let raw_val = &input[val_start..i];
        if i < bytes.len() {
            i += 1;
        }
        attrs.insert(name.to_owned(), decode_xml_entities(raw_val));
    }
    attrs
}

fn decode_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            break;
        };
        let entity = &after[..semi];
        match decode_single_entity(entity) {
            Some(ch) => out.push(ch),
            None => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn build_suite_context(attrs: &FxHashMap<String, String>) -> Result<JunitSuiteContext, String> {
    let file = attrs
        .get("file")
        .or_else(|| attrs.get("filepath"))
        .cloned()
        .or_else(|| {
            attrs
                .get("name")
                .filter(|n| looks_like_file_path(n))
                .cloned()
        });
    let time_ms = parse_junit_time_ms(attrs.get("time"))?;
    let tests_count = attrs
        .get("tests")
        .and_then(|v| v.trim().parse::<u64>().ok());
    Ok(JunitSuiteContext {
        file,
        time_ms,
        tests_count,
        has_testcases: false,
    })
}

fn flush_empty_suite(suite: &JunitSuiteContext, root: &Path, entries: &mut Vec<ParsedTestTiming>) {
    if suite.has_testcases {
        return;
    }
    let Some(file) = suite.file.as_deref() else {
        return;
    };
    let Some(duration_ms) = suite.time_ms else {
        return;
    };
    entries.push(ParsedTestTiming {
        test_file: normalize_test_path(file, root),
        duration_ms,
        test_count: suite.tests_count,
        reached_production_functions: None,
    });
}

fn build_testcase_entry(
    attrs: &FxHashMap<String, String>,
    suite_stack: &[JunitSuiteContext],
    root: &Path,
) -> Result<Option<ParsedTestTiming>, String> {
    let suite_file = suite_stack.iter().rev().find_map(|s| s.file.as_deref());
    let raw_file = attrs
        .get("file")
        .map(String::as_str)
        .or(suite_file)
        .or_else(|| attrs.get("classname").map(String::as_str));
    let Some(raw_file) = raw_file.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let duration_ms = parse_junit_time_ms(attrs.get("time"))?.unwrap_or(0.0);
    Ok(Some(ParsedTestTiming {
        test_file: normalize_test_path(raw_file, root),
        duration_ms,
        test_count: Some(1),
        reached_production_functions: None,
    }))
}

fn parse_junit_time_ms(raw: Option<&String>) -> Result<Option<f64>, String> {
    let Some(raw) = raw.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let seconds: f64 = raw
        .parse()
        .map_err(|_| format!("invalid JUnit `time` attribute: {raw}"))?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(format!("invalid JUnit `time` attribute: {raw}"));
    }
    Ok(Some(seconds * 1000.0))
}

fn looks_like_file_path(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.contains('/') || trimmed.contains('\\') {
        return true;
    }
    Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext,
                "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "svelte"
            )
        })
}

/// Normalize a raw test file path to a repo-relative forward-slash path.
pub(super) fn normalize_test_path(raw: &str, root: &Path) -> String {
    let posix = raw.trim().replace('\\', "/");
    let stripped = strip_root_prefix(&posix, root);
    let mut result = stripped.as_str();
    while let Some(next) = result.strip_prefix("./") {
        result = next;
    }
    result.to_owned()
}

fn strip_root_prefix(posix_path: &str, root: &Path) -> String {
    let raw_root = root.to_string_lossy().replace('\\', "/");
    let raw_trimmed = raw_root.trim_end_matches('/');
    if let Some(rest) = strip_prefix_with_slash(posix_path, raw_trimmed) {
        return rest.to_owned();
    }
    if let Ok(canonical) = dunce::canonicalize(root) {
        let canon_str = canonical.to_string_lossy().replace('\\', "/");
        let canon_trimmed = canon_str.trim_end_matches('/');
        if let Some(rest) = strip_prefix_with_slash(posix_path, canon_trimmed) {
            return rest.to_owned();
        }
    }
    posix_path.to_owned()
}

fn strip_prefix_with_slash<'a>(path: &'a str, root_prefix: &str) -> Option<&'a str> {
    if root_prefix.is_empty() {
        return None;
    }
    let rest = path.strip_prefix(root_prefix)?;
    rest.strip_prefix('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_vitest_jest_json_and_normalizes_paths() {
        let root = PathBuf::from("/workspace/repo");
        let raw = r#"{
            "testResults": [
                {
                    "name": "/workspace/repo/src/foo.test.ts",
                    "startTime": 1000,
                    "endTime": 2250.5,
                    "assertionResults": [{"title": "a"}, {"title": "b"}]
                },
                {
                    "name": "./src/bar.test.ts",
                    "perfStats": { "runtime": 420 },
                    "assertionResults": [{"title": "c"}]
                }
            ]
        }"#;
        let parsed = parse_timings_str(raw, &root).expect("parse vitest/jest");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].test_file, "src/bar.test.ts");
        assert!((parsed[0].duration_ms - 420.0).abs() < 1e-6);
        assert_eq!(parsed[0].test_count, Some(1));
        assert_eq!(parsed[1].test_file, "src/foo.test.ts");
        assert!((parsed[1].duration_ms - 1250.5).abs() < 1e-6);
        assert_eq!(parsed[1].test_count, Some(2));
    }

    #[test]
    fn parses_junit_xml_and_aggregates_testcases_by_file() {
        let root = PathBuf::from("/repo");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <!-- comment -->
        <testsuites>
            <testsuite name="src/math.test.ts" tests="2" time="0.75">
                <testcase classname="src/math.test.ts" name="adds &amp; subtracts" time="0.25" />
                <testcase file="/repo/src/math.test.ts" name="multiplies" time="0.50">
                    <system-out><![CDATA[ignored]]></system-out>
                </testcase>
            </testsuite>
            <testsuite filepath="src/empty-cases.test.ts" tests="3" time="1.2" />
        </testsuites>"#;
        let parsed = parse_timings_str(xml, &root).expect("parse junit");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].test_file, "src/empty-cases.test.ts");
        assert!((parsed[0].duration_ms - 1200.0).abs() < 1e-6);
        assert_eq!(parsed[0].test_count, Some(3));
        assert_eq!(parsed[1].test_file, "src/math.test.ts");
        assert!((parsed[1].duration_ms - 750.0).abs() < 1e-6);
        assert_eq!(parsed[1].test_count, Some(2));
    }

    #[test]
    fn parses_generic_json_array_and_wrapped_object() {
        let root = PathBuf::from("/repo");
        let array_json = r#"[
            { "testFile": "src\\a.test.ts", "durationMs": 100.5, "testCount": 4 },
            { "testFile": "./src/a.test.ts", "durationMs": 49.5, "testCount": 2 }
        ]"#;
        let parsed = parse_timings_str(array_json, &root).expect("parse array");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].test_file, "src/a.test.ts");
        assert!((parsed[0].duration_ms - 150.0).abs() < 1e-6);
        assert_eq!(parsed[0].test_count, Some(6));

        let wrapped = r#"{
            "tests": [
                {
                    "testFile": "src/b.test.ts",
                    "durationMs": 50,
                    "reachedProductionFunctions": ["src/b.ts::run"]
                }
            ]
        }"#;
        let parsed = parse_timings_str(wrapped, &root).expect("parse wrapped");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].test_file, "src/b.test.ts");
        assert_eq!(parsed[0].test_count, None);
        assert_eq!(
            parsed[0].reached_production_functions.as_deref(),
            Some(&["src/b.ts::run".to_owned()][..])
        );
    }

    #[test]
    fn rejects_empty_or_unknown_timings_shape() {
        let root = PathBuf::from("/repo");
        assert!(parse_timings_str("   ", &root).is_err());
        assert!(parse_timings_str(r#"{"unrelated": true}"#, &root).is_err());
        assert!(parse_timings_str("<other />", &root).is_err());
    }
}
