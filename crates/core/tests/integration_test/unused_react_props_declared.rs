//! `unused-component-prop` for a React prop that the props type declares and
//! the component never destructures or reads (issue #7194).

use super::common::{create_config, fixture_path};

fn findings(config: &fallow_config::ResolvedConfig) -> Vec<(String, u32, String, String)> {
    crate::run(config)
        .expect("analysis should succeed")
        .unused_component_props
        .iter()
        .map(|finding| {
            let prop = &finding.prop;
            let file = prop.path.file_name().expect("file name");
            (
                file.to_string_lossy().into_owned(),
                prop.line,
                prop.component_name.clone(),
                prop.prop_name.clone(),
            )
        })
        .collect()
}

/// `Quiet.tsx` holds the shapes that must stay quiet. `Exported.tsx` is an
/// internal exported component (not exposed by `main.tsx`), so it is reported.
/// `ExportedCard` in `ExportedFirst.tsx` and `LocalFirst.tsx` is re-exported by
/// `main.tsx`, so it keeps its public contract in both source orders.
#[test]
fn reports_each_declared_prop_without_a_read() {
    let config = create_config(fixture_path("unused-react-prop-declared"));
    let expected = [
        ("Exported.tsx", 2, "Exported"),
        ("Local.tsx", 2, "Taken"),
        ("Local.tsx", 4, "NeverRead"),
        ("Local.tsx", 7, "NeverTaken"),
        ("Local.tsx", 10, "Inline"),
    ]
    .map(|(file, line, component)| {
        (
            file.to_string(),
            line,
            component.to_string(),
            "isLast".to_string(),
        )
    });
    assert_eq!(findings(&config), expected);
}

/// The pattern matches the props parameter of `NeverRead` and `Inline`, and the
/// prop name of the components that destructure.
#[test]
fn ignore_pattern_matches_the_local_name() {
    let mut config = create_config(fixture_path("unused-react-prop-declared"));
    config.unused_component_props_ignore = Some(regex::Regex::new("^(_|props$)").expect("regex"));
    let components: Vec<String> = findings(&config)
        .into_iter()
        .map(|(_, _, component, _)| component)
        .collect();
    assert_eq!(components, ["Exported", "Taken", "NeverTaken"]);
}

fn write_project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (rel, content) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, content).expect("write file");
    }
    dir
}

const INTERNAL_EXPORTED_PROJECT: &[(&str, &str)] = &[
    (
        "package.json",
        r#"{
  "name": "app-repro",
  "private": true,
  "type": "module",
  "main": "src/main.tsx",
  "dependencies": { "react": "^19.0.0", "react-dom": "^19.0.0" }
}"#,
    ),
    (
        "src/Exported.tsx",
        r"type P1 = { label: string; isLast: boolean };
export const ExportedDestructured = ({ label, isLast }: P1) => <span>{label}</span>;

type P2 = { label: string; isLast: boolean };
export const ExportedOmitted = ({ label }: P2) => <span>{label}</span>;

type P3 = { label: string; isLast: boolean };
export const ExportedWhole = (props: P3) => <span>{props.label}</span>;

export const ExportedInline = (props: { label: string; isLast: boolean }) => (
  <span>{props.label}</span>
);

type P4 = { label: string; isLast: boolean };
const ExportedBelow = ({ label }: P4) => <span>{label}</span>;
export { ExportedBelow };

type P5 = { label: string; isLast: boolean };
export function ExportedFn({ label }: P5) {
  return <span>{label}</span>;
}

type P6 = { label: string; isLast: boolean };
export default function ExportedDefault({ label }: P6) {
  return <span>{label}</span>;
}
",
    ),
    (
        "src/components/BarrelCard.tsx",
        r"type BarrelProps = { label: string; isLast: boolean };
export const BarrelCard = ({ label }: BarrelProps) => <span>{label}</span>;
",
    ),
    (
        "src/components/index.ts",
        r#"export { BarrelCard } from "./BarrelCard";
"#,
    ),
    (
        "src/QuietExported.tsx",
        r#"import { memo } from "react";

type RestProps = { label: string; isLast: boolean };
export const WithRest = ({ label, ...rest }: RestProps) => <span {...rest}>{label}</span>;

type SpreadProps = { label: string; isLast: boolean };
export const WithSpread = (props: SpreadProps) => <div {...props}>{props.label}</div>;

type ComputedProps = { label: string; isLast: boolean };
export const WithComputed = (props: ComputedProps) => <span>{props["label" as keyof ComputedProps]}</span>;

type UnderscoreProps = { label: string; isLast: boolean };
export const WithUnderscore = (_props: UnderscoreProps) => <span />;

type MarkerProps = { label: string; paged?: false; onExport?: never };
export const WithMarker = ({ label }: MarkerProps) => <span>{label}</span>;

type MemoProps = { label: string; isLast: boolean };
export const WithComparator = memo(
  ({ label }: MemoProps) => <span>{label}</span>,
  (prev, next) => prev.isLast === next.isLast,
);

/** @public */
export const PublicTagged = ({ label, isLast }: { label: string; isLast: boolean }) => (
  <span>{label}</span>
);
"#,
    ),
    (
        "src/main.tsx",
        r#"import { createRoot } from "react-dom/client";
import ExportedDefault, {
  ExportedBelow,
  ExportedDestructured,
  ExportedFn,
  ExportedInline,
  ExportedOmitted,
  ExportedWhole,
} from "./Exported";
import { BarrelCard } from "./components";
import {
  PublicTagged,
  WithComparator,
  WithComputed,
  WithMarker,
  WithRest,
  WithSpread,
  WithUnderscore,
} from "./QuietExported";

type LocalInEntryProps = { label: string; isLast: boolean };
const LocalInEntry = ({ label }: LocalInEntryProps) => <span>{label}</span>;

export const EntryExported = ({ label, isLast }: { label: string; isLast: boolean }) => (
  <span>{label}</span>
);

createRoot(document.getElementById("root")!).render(
  <>
    <ExportedDestructured label="a" isLast />
    <ExportedOmitted label="b" isLast />
    <ExportedWhole label="c" isLast />
    <ExportedInline label="d" isLast />
    <ExportedBelow label="e" isLast />
    <ExportedFn label="f" isLast />
    <ExportedDefault label="g" isLast />
    <BarrelCard label="h" isLast />
    <LocalInEntry label="i" isLast />
    <WithRest label="j" isLast />
    <WithSpread label="k" isLast />
    <WithComputed label="l" isLast />
    <WithUnderscore label="m" isLast />
    <WithMarker label="n" />
    <WithComparator label="o" isLast />
    <PublicTagged label="p" isLast />
  </>,
);
"#,
    ),
];

/// Components exported from internal modules (never exposed by an entry point)
/// are judged regardless of export syntax (`export const`, `export { ... }`,
/// `export function`, `export default`, or internal barrel re-exports).
#[test]
fn reports_internal_exported_react_components_not_exposed_by_entry_point() {
    let dir = write_project(INTERNAL_EXPORTED_PROJECT);

    let config = create_config(dir.path().to_path_buf());
    let mut reported: Vec<(String, String)> = findings(&config)
        .into_iter()
        .map(|(_, _, component, prop)| (component, prop))
        .collect();
    reported.sort();

    let mut expected: Vec<(String, String)> = [
        ("BarrelCard", "isLast"),
        ("ExportedBelow", "isLast"),
        ("ExportedDefault", "isLast"),
        ("ExportedDestructured", "isLast"),
        ("ExportedFn", "isLast"),
        ("ExportedInline", "isLast"),
        ("ExportedOmitted", "isLast"),
        ("ExportedWhole", "isLast"),
        ("LocalInEntry", "isLast"),
    ]
    .into_iter()
    .map(|(c, p)| (c.to_string(), p.to_string()))
    .collect();
    expected.sort();

    assert_eq!(reported, expected);
}

/// Components exposed by a package entry point (directly, via named/aliased/star/
/// namespace/default re-exports, or sharing a props type with an entry-exposed
/// component in either source order) abstain as public API, while internal
/// exported helpers in the same package are still reported.
#[test]
fn abstains_on_entry_exposed_library_components_and_reports_internal_helpers() {
    let dir = write_project(&[
        (
            "package.json",
            r#"{
  "name": "ui-lib",
  "type": "module",
  "exports": "./src/index.ts",
  "dependencies": { "react": "^19.0.0" }
}"#,
        ),
        (
            "src/index.ts",
            r#"export { PublicButton, PublicSpec, PublicAliased } from "./PublicButton";
export * from "./StarExported";
export * as UI from "./NsExported";
export { default as DefaultExported } from "./DefaultExported";
export { default as MemoExported } from "./MemoExported";
export { ExportedCard as FirstCard } from "./ExportedFirst";
export { ExportedCard as SecondCard } from "./LocalFirst";
"#,
        ),
        (
            "src/InternalHelper.tsx",
            r"type HelperProps = { label: string; isLast: boolean };
export const InternalHelper = ({ label }: HelperProps) => <span>{label}</span>;
",
        ),
        (
            "src/PublicButton.tsx",
            r#"import { InternalHelper } from "./InternalHelper";

type ButtonProps = { label: string; isLast: boolean };
export const PublicButton = ({ label, isLast }: ButtonProps) => (
  <InternalHelper label={label} isLast />
);

type SpecProps = { label: string; isLast: boolean };
const PublicSpec = ({ label }: SpecProps) => <span>{label}</span>;
export { PublicSpec };

type AliasProps = { label: string; isLast: boolean };
const InternalAliased = ({ label }: AliasProps) => <span>{label}</span>;
export { InternalAliased as PublicAliased };
"#,
        ),
        (
            "src/StarExported.tsx",
            r"type StarProps = { label: string; isLast: boolean };
export const StarExported = ({ label }: StarProps) => <span>{label}</span>;
",
        ),
        (
            "src/NsExported.tsx",
            r"type NsProps = { label: string; isLast: boolean };
export const NsExported = ({ label }: NsProps) => <span>{label}</span>;
",
        ),
        (
            "src/DefaultExported.tsx",
            r"type DefaultProps = { label: string; isLast: boolean };
export default function DefaultExported({ label }: DefaultProps) {
  return <span>{label}</span>;
}
",
        ),
        (
            "src/MemoExported.tsx",
            r#"import { memo } from "react";

type MemoProps = { label: string; isLast: boolean };
const InnerMemo = ({ label }: MemoProps) => <span>{label}</span>;
export default memo(InnerMemo);
"#,
        ),
        (
            "src/ExportedFirst.tsx",
            r#"type SharedProps = { label: string; isLast: boolean };
export const ExportedCard = ({ label }: SharedProps) => <i>{label}</i>;
const LocalCard = ({ label }: SharedProps) => <b>{label}</b>;
export const UseLocalFirst = () => <LocalCard label="a" isLast />;
"#,
        ),
        (
            "src/LocalFirst.tsx",
            r#"type SharedProps = { label: string; isLast: boolean };
const LocalCard = ({ label }: SharedProps) => <b>{label}</b>;
export const ExportedCard = ({ label }: SharedProps) => <i>{label}</i>;
export const UseExportedFirst = () => <LocalCard label="a" isLast />;
"#,
        ),
    ]);

    let config = create_config(dir.path().to_path_buf());
    let reported: Vec<(String, String)> = findings(&config)
        .into_iter()
        .map(|(_, _, component, prop)| (component, prop))
        .collect();

    assert_eq!(
        reported,
        vec![("InternalHelper".to_string(), "isLast".to_string())]
    );
}
