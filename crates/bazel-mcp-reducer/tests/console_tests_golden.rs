use std::{fs, path::Path};

use bazel_mcp_reducer::{
    console_test_diagnostic, executed_cases_diagnostic, normalize_terminal_text,
    parse_console_tests, parse_reported_test_cases,
};
use bazel_mcp_types::{Diagnostic, TestStatus};
use serde::Serialize;

/// Each console fixture is one run whose BEP carried no test results; the
/// second element says whether Bazel exited non-zero.
const CONSOLE_CASES: [(&str, bool); 3] = [
    ("failing-footer", true),
    ("flaky-then-pass", false),
    ("timeout", true),
];

const XML_CASES: [&str; 4] = [
    "zero-cases",
    "filtered-cases",
    "gtest-not-run",
    "bazel-placeholder",
];

#[derive(Serialize)]
struct GoldenTarget<'a> {
    label: &'a str,
    status: Option<TestStatus>,
    failed_to_build: bool,
    attempts: u32,
    duration_ms: Option<u64>,
    log_path: Option<&'a str>,
}

#[derive(Serialize)]
struct GoldenFooter {
    executed: usize,
    total: usize,
    passed: usize,
    failed: usize,
    failed_to_build: usize,
    skipped: usize,
}

#[derive(Serialize)]
struct GoldenConsole<'a> {
    targets: Vec<GoldenTarget<'a>>,
    footer: Option<GoldenFooter>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Serialize)]
struct GoldenCases {
    /// False when the document cannot say which cases ran.
    case_list_known: bool,
    diagnostic: Option<Diagnostic>,
}

#[test]
fn console_test_goldens_preserve_reviewed_reducer_behavior() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/console-tests");
    for (case, invocation_failed) in CONSOLE_CASES {
        let prefix = root.join(case);
        let input = fs::read(prefix.with_extension("log")).unwrap();
        let normalized = normalize_terminal_text(&input);
        let summary = parse_console_tests(&[&normalized]);
        let mut targets = Vec::new();
        let mut diagnostics = Vec::new();
        for target in &summary.targets {
            let status = target.final_status(invocation_failed);
            if let Some(status) = status {
                diagnostics.extend(console_test_diagnostic(target, status, 900));
            }
            targets.push(GoldenTarget {
                label: &target.label,
                status,
                failed_to_build: target.failed_to_build,
                attempts: target.attempts,
                duration_ms: target.duration_ms,
                log_path: target.log_path.as_deref(),
            });
        }
        let output = GoldenConsole {
            targets,
            footer: summary.footer.map(|footer| GoldenFooter {
                executed: footer.executed,
                total: footer.total,
                passed: footer.passed,
                failed: footer.failed,
                failed_to_build: footer.failed_to_build,
                skipped: footer.skipped,
            }),
            diagnostics,
        };
        assert_golden(&prefix, &output, case);
    }
}

#[test]
fn executed_case_goldens_preserve_reviewed_reducer_behavior() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-xml");
    for case in XML_CASES {
        let prefix = root.join(case);
        let input = fs::read_to_string(prefix.with_extension("xml")).unwrap();
        let cases = parse_reported_test_cases(&input, "//pkg:filtered_test").unwrap();
        let output = GoldenCases {
            case_list_known: cases.is_some(),
            diagnostic: cases.map(|cases| {
                executed_cases_diagnostic(
                    "//pkg:filtered_test",
                    "--test_filter=TestInvoice",
                    &cases,
                    600,
                )
            }),
        };
        assert_golden(&prefix, &output, case);
    }
}

fn assert_golden<T: Serialize>(prefix: &Path, output: &T, case: &str) {
    let actual = serde_json::to_string_pretty(output).unwrap() + "\n";
    let expected_path = prefix.with_extension("expected.json");
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        fs::write(&expected_path, &actual).unwrap();
    } else {
        let expected = fs::read_to_string(&expected_path).unwrap_or_else(|error| {
            panic!(
                "missing reviewed golden {}: {error}; run UPDATE_GOLDENS=1 cargo test -p bazel-mcp-reducer --test console_tests_golden",
                expected_path.display()
            )
        });
        assert_eq!(actual, expected, "console test golden changed for {case}");
    }
}
