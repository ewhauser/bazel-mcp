//! Deterministic recovery of test outcomes from Bazel's console output.
//!
//! BEP is the primary source of test results. When an invocation produces no
//! BEP test events, Bazel's terminal summary still names every test target,
//! its final status, and the log of each failure. This module parses that
//! bounded console tail so failed runs do not collapse to all-zero counters.

use std::collections::{BTreeMap, VecDeque};

use bazel_mcp_types::{Diagnostic, DiagnosticCategory, Severity, TestStatus};

const MAX_TARGETS: usize = 2_000;
const MAX_LABEL_BYTES: usize = 1_000;
const MAX_PATH_BYTES: usize = 4 * 1024;
const MAX_OUTPUT_LINES: usize = 40;
const MAX_OUTPUT_LINE_BYTES: usize = 400;
const OUTPUT_HEADER: &str = "==================== Test output for ";

/// One test target recovered from the console.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConsoleTestTarget {
    pub label: String,
    /// Final status from the per-target summary line. `None` when only a
    /// `FAIL:`-style event line was seen for the target.
    pub status: Option<TestStatus>,
    /// The target could not be built, so no test ran.
    pub failed_to_build: bool,
    pub attempts: u32,
    pub duration_ms: Option<u64>,
    /// Detail from the event line, such as `Exit 1`.
    pub detail: Option<String>,
    pub log_path: Option<String>,
    /// Tail of the last `Test output for` block printed for the target.
    pub output_tail: Vec<String>,
    saw_failure_event: bool,
    saw_flaky_event: bool,
}

impl ConsoleTestTarget {
    /// The status to report when BEP has no result for the target.
    ///
    /// The per-target summary line is authoritative, so a target that failed
    /// an attempt and then passed is `Flaky`, never `Failed`. Without a
    /// summary line, a failure event counts only when the invocation failed
    /// and no flaky event was printed for the target.
    #[must_use]
    pub fn final_status(&self, invocation_failed: bool) -> Option<TestStatus> {
        if let Some(status) = self.status {
            return Some(status);
        }
        if self.saw_flaky_event {
            return Some(TestStatus::Flaky);
        }
        (self.saw_failure_event && invocation_failed).then_some(TestStatus::Failed)
    }
}

/// Counts from Bazel's `Executed N out of M tests: …` footer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConsoleTestFooter {
    pub executed: usize,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub failed_to_build: usize,
    pub skipped: usize,
}

impl ConsoleTestFooter {
    /// Every test target passed and the footer reported nothing else.
    #[must_use]
    pub const fn all_passed(&self) -> bool {
        self.total > 0
            && self.passed == self.total
            && self.failed == 0
            && self.failed_to_build == 0
            && self.skipped == 0
    }
}

/// Test outcomes recovered from the console, ordered by label.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConsoleTestSummary {
    pub targets: Vec<ConsoleTestTarget>,
    pub footer: Option<ConsoleTestFooter>,
}

/// Parses already-normalized console streams. Later streams refine earlier
/// ones; Bazel splits event lines and the result summary across stderr and
/// stdout.
#[must_use]
pub fn parse_console_tests(streams: &[&str]) -> ConsoleTestSummary {
    let mut targets = BTreeMap::<String, ConsoleTestTarget>::new();
    let mut footer = None;
    for stream in streams {
        let mut block: Option<(String, VecDeque<String>)> = None;
        let mut pending_logs: Option<String> = None;
        for line in stream.lines() {
            let trimmed = line.trim();
            if let Some((label, lines)) = &mut block {
                if is_block_terminator(trimmed) {
                    if let Some(target) = target_entry(&mut targets, label) {
                        target.output_tail = std::mem::take(lines).into();
                    }
                    block = None;
                } else if !trimmed.is_empty() {
                    if lines.len() == MAX_OUTPUT_LINES {
                        lines.pop_front();
                    }
                    lines.push_back(bounded(line.trim_end(), MAX_OUTPUT_LINE_BYTES));
                }
                continue;
            }
            if let Some(label) = trimmed
                .strip_prefix(OUTPUT_HEADER)
                .and_then(|rest| rest.strip_suffix(':'))
            {
                block = Some((label.to_owned(), VecDeque::new()));
                pending_logs = None;
                continue;
            }
            if let Some(label) = &pending_logs {
                if is_indented(line) && is_log_path(trimmed) {
                    if let Some(target) = target_entry(&mut targets, label) {
                        record_log_path(target, trimmed);
                    }
                    continue;
                }
                pending_logs = None;
            }
            if let Some(event) = parse_event_line(trimmed) {
                if let Some(target) = target_entry(&mut targets, event.label) {
                    match event.kind {
                        EventKind::Flaky => target.saw_flaky_event = true,
                        EventKind::Failure => target.saw_failure_event = true,
                    }
                    if event.detail.is_some() {
                        target.detail = event.detail.map(|detail| bounded(detail, 200));
                    }
                    if let Some(path) = event.log_path {
                        record_log_path(target, path);
                    }
                    pending_logs = Some(event.label.to_owned());
                }
                continue;
            }
            if let Some(result) = parse_result_line(trimmed) {
                if let Some(target) = target_entry(&mut targets, result.label) {
                    target.status = result.status;
                    target.failed_to_build = result.failed_to_build;
                    target.attempts = result.attempts;
                    target.duration_ms = result.duration_ms;
                    pending_logs = (result.status != Some(TestStatus::Passed))
                        .then(|| result.label.to_owned());
                }
                continue;
            }
            if let Some(parsed) = parse_footer(trimmed) {
                footer = Some(parsed);
            }
        }
        // A block cut off by the bounded tail still carries useful evidence.
        if let Some((label, lines)) = block
            && let Some(target) = target_entry(&mut targets, &label)
            && target.output_tail.is_empty()
        {
            target.output_tail = lines.into();
        }
    }
    ConsoleTestSummary {
        targets: targets.into_values().collect(),
        footer,
    }
}

/// Builds the diagnostic for one target that finally did not pass: its
/// status, log path, and the tail of its console test output.
#[must_use]
pub fn console_test_diagnostic(
    target: &ConsoleTestTarget,
    status: TestStatus,
    max_bytes: usize,
) -> Option<Diagnostic> {
    let prefix = match status {
        TestStatus::Passed | TestStatus::Skipped | TestStatus::Flaky => return None,
        TestStatus::Failed => "Test failed",
        TestStatus::TimedOut => "Test timed out",
        TestStatus::Incomplete => "Test was incomplete",
        TestStatus::Remote => "Test result was unavailable",
    };
    let mut message = format!("{prefix}: {}", target.label);
    if let Some(detail) = &target.detail {
        message.push_str(&format!(" ({detail})"));
    }
    if let Some(path) = &target.log_path {
        message.push_str(&format!("; log: {path}"));
    }
    // Keep the end of the output: the failure is reported last.
    let mut tail = Vec::new();
    let mut used = message.len();
    for line in target.output_tail.iter().rev() {
        let next = used.saturating_add(line.len()).saturating_add(1);
        if next > max_bytes {
            break;
        }
        used = next;
        tail.push(line.as_str());
    }
    for line in tail.into_iter().rev() {
        message.push('\n');
        message.push_str(line);
    }
    Some(Diagnostic {
        severity: Severity::Error,
        category: DiagnosticCategory::Test,
        message,
        location: None,
        target: Some(target.label.clone()),
        action: None,
        repetition_count: 1,
    })
}

fn target_entry<'a>(
    targets: &'a mut BTreeMap<String, ConsoleTestTarget>,
    label: &str,
) -> Option<&'a mut ConsoleTestTarget> {
    if label.len() > MAX_LABEL_BYTES
        || (!targets.contains_key(label) && targets.len() >= MAX_TARGETS)
    {
        return None;
    }
    Some(
        targets
            .entry(label.to_owned())
            .or_insert_with(|| ConsoleTestTarget {
                label: label.to_owned(),
                attempts: 1,
                ..ConsoleTestTarget::default()
            }),
    )
}

/// Prefers the final attempt's `test.log` over per-attempt logs.
fn record_log_path(target: &mut ConsoleTestTarget, path: &str) {
    if path.len() > MAX_PATH_BYTES {
        return;
    }
    let is_final = |value: &str| value.replace('\\', "/").ends_with("/test.log");
    if target.log_path.as_deref().is_some_and(is_final) && !is_final(path) {
        return;
    }
    target.log_path = Some(path.to_owned());
}

fn is_block_terminator(line: &str) -> bool {
    line.len() >= 20 && line.bytes().all(|byte| byte == b'=')
}

fn is_indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

fn is_log_path(value: &str) -> bool {
    let absolute = value.starts_with('/')
        || (value.len() > 2
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':');
    absolute && value.ends_with(".log") && !value.contains(char::is_whitespace)
}

fn is_label(value: &str) -> bool {
    (value.starts_with("//") || value.starts_with('@')) && value.contains("//")
}

enum EventKind {
    Failure,
    Flaky,
}

struct EventLine<'a> {
    kind: EventKind,
    label: &'a str,
    detail: Option<&'a str>,
    log_path: Option<&'a str>,
}

/// Parses `FAIL: //t (Exit 1) (see /…/test.log)`, `TIMEOUT: //t (Summary)`,
/// and `FLAKY: //t (Summary)`.
fn parse_event_line(line: &str) -> Option<EventLine<'_>> {
    let (kind, rest) = if let Some(rest) = line.strip_prefix("FAIL: ") {
        (EventKind::Failure, rest)
    } else if let Some(rest) = line.strip_prefix("TIMEOUT: ") {
        (EventKind::Failure, rest)
    } else {
        (EventKind::Flaky, line.strip_prefix("FLAKY: ")?)
    };
    let (label, mut rest) = rest
        .split_once(' ')
        .map_or((rest, ""), |(label, rest)| (label, rest.trim()));
    if !is_label(label) {
        return None;
    }
    let mut detail = None;
    let mut log_path = None;
    while let Some(group) = rest.strip_prefix('(') {
        let Some((group, after)) = group.split_once(')') else {
            break;
        };
        rest = after.trim_start();
        if let Some(path) = group.strip_prefix("see ") {
            log_path = Some(path.trim());
        } else if group != "Summary" && !group.starts_with("shard ") && !group.starts_with("run ") {
            detail = Some(group);
        }
    }
    Some(EventLine {
        kind,
        label,
        detail,
        log_path,
    })
}

struct ResultLine<'a> {
    label: &'a str,
    status: Option<TestStatus>,
    failed_to_build: bool,
    attempts: u32,
    duration_ms: Option<u64>,
}

/// Parses `--test_summary=short` lines such as
/// `//pkg:t   (cached) PASSED in 0.3s` and
/// `//pkg:t   FLAKY, failed in 1 out of 2 in 0.5s`.
fn parse_result_line(line: &str) -> Option<ResultLine<'_>> {
    let (label, rest) = line.split_once(char::is_whitespace)?;
    if !is_label(label) {
        return None;
    }
    let rest = rest.trim();
    let rest = rest.strip_prefix("(cached) ").unwrap_or(rest).trim_start();
    const STATUSES: [(&str, Option<TestStatus>, bool); 10] = [
        ("PASSED", Some(TestStatus::Passed), false),
        ("FAILED TO BUILD", None, true),
        ("FAILED", Some(TestStatus::Failed), false),
        ("FLAKY", Some(TestStatus::Flaky), false),
        ("TIMEOUT", Some(TestStatus::TimedOut), false),
        ("NO STATUS", Some(TestStatus::Incomplete), false),
        ("INCOMPLETE", Some(TestStatus::Incomplete), false),
        (
            "BLAZE HALTED BEFORE TESTING",
            Some(TestStatus::Incomplete),
            false,
        ),
        ("REMOTE FAILURE", Some(TestStatus::Remote), false),
        ("SKIPPED", Some(TestStatus::Skipped), false),
    ];
    let (status, failed_to_build, rest) = STATUSES.iter().find_map(|(name, status, build)| {
        let rest = rest.strip_prefix(name)?;
        (rest.is_empty() || rest.starts_with([' ', ','])).then_some((*status, *build, rest))
    })?;
    let attempts = rest
        .split_once(" out of ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1);
    let duration_ms = rest
        .rsplit_once(" in ")
        .and_then(|(_, value)| value.trim().strip_suffix('s'))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|seconds| (seconds * 1_000.0).round() as u64);
    Some(ResultLine {
        label,
        status,
        failed_to_build,
        attempts,
        duration_ms,
    })
}

/// Parses `Executed 2 out of 2 tests: 1 test passes and 1 fails remotely.`
fn parse_footer(line: &str) -> Option<ConsoleTestFooter> {
    let line = line.strip_prefix("INFO: ").unwrap_or(line);
    let rest = line.strip_prefix("Executed ")?;
    let (executed, rest) = rest.split_once(" out of ")?;
    let executed = executed.parse::<usize>().ok()?;
    let (total, rest) = rest.split_once(" test")?;
    let total = total.parse::<usize>().ok()?;
    let rest = rest
        .strip_prefix(": ")
        .or_else(|| rest.strip_prefix("s: "))?;
    let rest = rest.trim_end().strip_suffix('.')?;
    if executed > total {
        return None;
    }
    let mut footer = ConsoleTestFooter {
        executed,
        total,
        ..ConsoleTestFooter::default()
    };
    for clause in rest.split(", ").flat_map(|part| part.split(" and ")) {
        let (count, what) = clause.trim().split_once(' ')?;
        let count = count.parse::<usize>().ok()?;
        match what {
            "test passes" | "tests pass" => footer.passed += count,
            "fails to build" | "fail to build" => footer.failed_to_build += count,
            "fails locally" | "fail locally" | "fails remotely" | "fail remotely" => {
                footer.failed += count;
            }
            "was skipped" | "were skipped" => footer.skipped += count,
            _ => return None,
        }
    }
    Some(footer)
}

fn bounded(value: &str, maximum_bytes: usize) -> String {
    crate::diagnostics::bounded_text(value, maximum_bytes)
}

#[cfg(test)]
mod tests {
    use bazel_mcp_types::TestStatus;

    use super::{ConsoleTestFooter, console_test_diagnostic, parse_console_tests, parse_footer};

    #[test]
    fn parses_passing_and_failing_footers() {
        assert!(
            parse_footer("INFO: Executed 0 out of 2 tests: 2 tests pass.")
                .unwrap()
                .all_passed()
        );
        assert!(
            parse_footer("Executed 1 out of 1 test: 1 test passes.")
                .unwrap()
                .all_passed()
        );
        assert_eq!(
            parse_footer("Executed 2 out of 2 tests: 1 test passes and 1 fails remotely."),
            Some(ConsoleTestFooter {
                executed: 2,
                total: 2,
                passed: 1,
                failed: 1,
                ..ConsoleTestFooter::default()
            })
        );
        assert_eq!(
            parse_footer(
                "Executed 3 out of 6 tests: 2 tests pass, 1 fails to build, 2 fail locally and 1 was skipped."
            ),
            Some(ConsoleTestFooter {
                executed: 3,
                total: 6,
                passed: 2,
                failed: 2,
                failed_to_build: 1,
                skipped: 1,
            })
        );
        assert_eq!(
            parse_footer("Executed 3 out of 2 tests: 2 tests pass."),
            None
        );
        assert_eq!(
            parse_footer("Executed 2 out of 2 tests: 2 tests explode."),
            None
        );
    }

    #[test]
    fn failure_event_without_summary_counts_only_for_failed_invocations() {
        let summary = parse_console_tests(&[
            "FAIL: //pkg:a (Exit 1) (see /o/execroot/_main/bazel-out/k8/testlogs/pkg/a/test.log)\nFLAKY: //pkg:b (Summary)\n      /o/execroot/_main/bazel-out/k8/testlogs/pkg/b/test_attempts/attempt_1.log\n",
        ]);
        assert_eq!(summary.targets.len(), 2);
        assert_eq!(
            summary.targets[0].final_status(true),
            Some(TestStatus::Failed)
        );
        assert_eq!(summary.targets[0].final_status(false), None);
        assert_eq!(
            summary.targets[1].final_status(true),
            Some(TestStatus::Flaky)
        );
        assert!(
            summary.targets[1]
                .log_path
                .as_deref()
                .unwrap()
                .ends_with("attempt_1.log")
        );
    }

    #[test]
    fn diagnostic_keeps_the_end_of_the_output_within_its_budget() {
        let mut console = String::from("==================== Test output for //pkg:a:\n");
        for index in 0..30 {
            console.push_str(&format!("line {index} of noisy test output\n"));
        }
        console.push_str(&"=".repeat(80));
        console.push_str("\n//pkg:a    FAILED in 0.1s\n  /o/execroot/_main/bazel-out/k8/testlogs/pkg/a/test.log\n");
        let summary = parse_console_tests(&[&console]);
        let diagnostic =
            console_test_diagnostic(&summary.targets[0], TestStatus::Failed, 300).unwrap();
        assert!(diagnostic.message.len() <= 300);
        assert!(diagnostic.message.starts_with(
            "Test failed: //pkg:a; log: /o/execroot/_main/bazel-out/k8/testlogs/pkg/a/test.log\n"
        ));
        assert!(diagnostic.message.ends_with("line 29 of noisy test output"));
        assert!(!diagnostic.message.contains("line 0 of"));
    }
}
