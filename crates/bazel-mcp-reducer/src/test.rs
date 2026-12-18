use bazel_mcp_types::{Diagnostic, DiagnosticCategory, Severity, TestCase, TestStatus};
use quick_xml::de::from_str;
use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TestXmlError {
    #[error(transparent)]
    Xml(#[from] quick_xml::DeError),
}

#[derive(Debug, Deserialize)]
struct Document {
    #[serde(rename = "testsuite", default)]
    suites: Vec<Suite>,
    #[serde(rename = "testcase", default)]
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Suite {
    #[serde(rename = "testcase", default)]
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Case {
    #[serde(rename = "@name", default)]
    name: String,
    #[serde(rename = "@time")]
    time: Option<f64>,
    #[serde(rename = "@status")]
    status: Option<String>,
    failure: Option<Message>,
    error: Option<Message>,
    skipped: Option<Message>,
}

#[derive(Debug, Deserialize)]
struct Message {
    #[serde(rename = "@message")]
    message: Option<String>,
    #[serde(rename = "$text")]
    text: Option<String>,
}

pub fn parse_test_xml(input: &str) -> Result<Vec<TestCase>, TestXmlError> {
    Ok(parse_cases(input)?
        .into_iter()
        .map(|(case, _)| case)
        .collect())
}

/// Lists the test cases a target reported in `test.xml`, without cases the
/// framework recorded as not run (gtest `status="notrun"`).
///
/// Returns `None` when the document is the placeholder Bazel writes for a test
/// that produced no XML of its own: one case named after the target, which
/// says nothing about the cases that ran.
pub fn parse_reported_test_cases(
    input: &str,
    label: &str,
) -> Result<Option<Vec<TestCase>>, TestXmlError> {
    let cases = parse_cases(input)?;
    if let [(case, _)] = cases.as_slice()
        && is_placeholder_case_name(&case.name, label)
    {
        return Ok(None);
    }
    Ok(Some(
        cases
            .into_iter()
            .filter(|(_, not_run)| !not_run)
            .map(|(case, _)| case)
            .collect(),
    ))
}

/// Number of cases that actually executed: reported and not skipped.
#[must_use]
pub fn executed_case_count(cases: &[TestCase]) -> usize {
    cases
        .iter()
        .filter(|case| case.status != TestStatus::Skipped)
        .count()
}

/// Describes the cases a filtered test target executed. A target that executed
/// none is a warning: the run passes although the filter selected nothing.
#[must_use]
pub fn executed_cases_diagnostic(
    label: &str,
    selector: &str,
    cases: &[TestCase],
    max_bytes: usize,
) -> Diagnostic {
    let executed = executed_case_count(cases);
    let (severity, message) = if executed == 0 {
        (
            Severity::Warning,
            format!("No test cases executed in {label}: {selector} selected nothing"),
        )
    } else {
        let mut message = format!(
            "Executed {executed} test case{} in {label}: ",
            if executed == 1 { "" } else { "s" }
        );
        let mut listed = 0_usize;
        for case in cases {
            let status = match case.status {
                TestStatus::Passed => "passed",
                TestStatus::Skipped => "skipped",
                TestStatus::Flaky => "flaky",
                TestStatus::TimedOut => "timed out",
                _ => "failed",
            };
            let separator = if listed == 0 { "" } else { ", " };
            let entry = format!("{separator}{} {status}", case.name);
            // Reserve room for the omission marker.
            if message.len() + entry.len() + 24 > max_bytes {
                break;
            }
            message.push_str(&entry);
            listed += 1;
        }
        if listed < cases.len() {
            let separator = if listed == 0 { "" } else { ", " };
            message.push_str(&format!("{separator}… {} more", cases.len() - listed));
        }
        (Severity::Note, message)
    };
    Diagnostic {
        severity,
        category: DiagnosticCategory::Test,
        message,
        location: None,
        target: Some(label.to_owned()),
        action: None,
        repetition_count: 1,
    }
}

fn is_placeholder_case_name(name: &str, label: &str) -> bool {
    let label = label.rsplit_once("//").map_or(label, |(_, label)| label);
    let (package, target) = label.split_once(':').unwrap_or(("", label));
    if package.is_empty() {
        name == target
    } else {
        name.strip_prefix(package)
            .and_then(|rest| rest.strip_prefix('/'))
            == Some(target)
    }
}

fn parse_cases(input: &str) -> Result<Vec<(TestCase, bool)>, TestXmlError> {
    let document: Document = from_str(input)?;
    Ok(document
        .cases
        .into_iter()
        .chain(document.suites.into_iter().flat_map(|suite| suite.cases))
        .map(|case| {
            let (status, detail) = if let Some(message) = case.failure.or(case.error) {
                (TestStatus::Failed, message.message.or(message.text))
            } else if let Some(message) = case.skipped {
                (TestStatus::Skipped, message.message.or(message.text))
            } else {
                (TestStatus::Passed, None)
            };
            let not_run = case
                .status
                .as_deref()
                .is_some_and(|status| status.eq_ignore_ascii_case("notrun"));
            (
                TestCase {
                    name: case.name,
                    status,
                    duration_ms: case.time.and_then(duration_ms),
                    message: detail,
                },
                not_run,
            )
        })
        .collect())
}

fn duration_ms(seconds: f64) -> Option<u64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let milliseconds = seconds * 1_000.0;
    if milliseconds >= u64::MAX as f64 {
        Some(u64::MAX)
    } else {
        Some(milliseconds as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_finite_and_negative_test_durations() {
        assert_eq!(duration_ms(-1.0), None);
        assert_eq!(duration_ms(f64::NAN), None);
        assert_eq!(duration_ms(f64::INFINITY), None);
        assert_eq!(duration_ms(1.25), Some(1_250));
        assert_eq!(duration_ms(f64::MAX), Some(u64::MAX));
    }

    #[test]
    fn parses_direct_testsuite_root() {
        let cases = parse_test_xml(
            r#"<testsuite><testcase name="one" time="0.25"><failure message="bad"/></testcase></testsuite>"#,
        )
        .unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].name, "one");
        assert_eq!(cases[0].status, TestStatus::Failed);
        assert_eq!(cases[0].duration_ms, Some(250));
        assert_eq!(cases[0].message.as_deref(), Some("bad"));
    }

    #[test]
    fn parses_testsuites_wrapper() {
        let cases = parse_test_xml(
            r#"<testsuites><testsuite><testcase name="ok"/><testcase name="skip"><skipped message="later"/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].status, TestStatus::Passed);
        assert_eq!(cases[1].status, TestStatus::Skipped);
        assert_eq!(cases[1].message.as_deref(), Some("later"));
    }

    #[test]
    fn reported_cases_drop_not_run_and_detect_bazel_placeholder() {
        let cases = parse_reported_test_cases(
            r#"<testsuites><testsuite><testcase name="Ran" status="run"/><testcase name="DISABLED_Off" status="notrun"/></testsuite></testsuites>"#,
            "//pkg:t",
        )
        .unwrap()
        .unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].name, "Ran");

        let placeholder = r#"<testsuites><testsuite name="pkg/t" tests="1" failures="0" errors="0"><testcase name="pkg/t" status="run" duration="0" time="0"></testcase></testsuite></testsuites>"#;
        assert_eq!(
            parse_reported_test_cases(placeholder, "//pkg:t").unwrap(),
            None
        );
        assert_eq!(
            parse_reported_test_cases(placeholder, "//other:t")
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        let empty = parse_reported_test_cases(
            r#"<testsuites><testsuite name="pkg" tests="0"></testsuite></testsuites>"#,
            "//pkg:t",
        )
        .unwrap()
        .unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn executed_case_listing_is_bounded_and_flags_empty_selections() {
        let case = |name: &str, status| TestCase {
            name: name.to_owned(),
            status,
            duration_ms: None,
            message: None,
        };
        let empty = executed_cases_diagnostic("//pkg:t", "--test_filter=Nope", &[], 400);
        assert_eq!(empty.severity, Severity::Warning);
        assert_eq!(
            empty.message,
            "No test cases executed in //pkg:t: --test_filter=Nope selected nothing"
        );
        let only_skipped = executed_cases_diagnostic(
            "//pkg:t",
            "--test_filter=Skip",
            &[case("TestSkip", TestStatus::Skipped)],
            400,
        );
        assert_eq!(only_skipped.severity, Severity::Warning);

        let listed = executed_cases_diagnostic(
            "//pkg:t",
            "--test_filter=Test",
            &[
                case("TestA", TestStatus::Passed),
                case("TestB", TestStatus::Failed),
            ],
            400,
        );
        assert_eq!(listed.severity, Severity::Note);
        assert_eq!(
            listed.message,
            "Executed 2 test cases in //pkg:t: TestA passed, TestB failed"
        );

        let many = (0..100)
            .map(|index| case(&format!("TestCaseNumber{index}"), TestStatus::Passed))
            .collect::<Vec<_>>();
        let bounded = executed_cases_diagnostic("//pkg:t", "--test_filter=Test", &many, 200);
        assert!(bounded.message.len() <= 200);
        assert!(
            bounded
                .message
                .starts_with("Executed 100 test cases in //pkg:t: TestCaseNumber0 passed")
        );
        assert!(bounded.message.ends_with(" more"));
    }
}
