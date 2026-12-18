//! Failed-test artifact acquisition and durable snapshot orchestration.

use std::path::{Path, PathBuf};

use bazel_mcp_reducer::{
    ConsoleTestSummary, TestEvidenceInput, TestEvidenceReducer, console_test_diagnostic,
    executed_case_count, executed_cases_diagnostic, normalize_terminal_text,
    parse_reported_test_cases, parse_test_xml,
};
use bazel_mcp_store::InvocationPaths;
use bazel_mcp_types::{
    Artifact, ArtifactKind, DiagnosticCategory, InvocationSummary, TargetCounts, TargetResult,
    TestCounts, TestResult, TestStatus,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{
    evidence::create_private_file,
    inspection::EvidenceRecord,
    service::{InvocationService, bounded_text},
};

impl InvocationService {
    pub(crate) async fn enrich_tests(
        &self,
        paths: &InvocationPaths,
        workspace: &Path,
        summary: &mut bazel_mcp_types::InvocationSummary,
        artifacts: &[bazel_mcp_types::Artifact],
    ) {
        if !summary
            .tests
            .iter()
            .any(|test| test.status != TestStatus::Passed)
        {
            return;
        }

        let raw_temporary = paths.test_logs_raw.with_extension("tmp");
        let evidence_temporary = paths.test_log_evidence.with_extension("tmp");
        if tokio::fs::try_exists(&paths.test_logs_raw)
            .await
            .unwrap_or(false)
            || tokio::fs::try_exists(&paths.test_log_evidence)
                .await
                .unwrap_or(false)
        {
            for test in summary
                .tests
                .iter_mut()
                .filter(|test| test.status != TestStatus::Passed)
            {
                test.test_log_available = false;
                test.test_log_unavailable_reason =
                    Some("test_log_snapshot_already_exists".to_owned());
            }
            return;
        }

        let (raw, evidence) = tokio::join!(
            create_private_file(&raw_temporary),
            create_private_file(&evidence_temporary)
        );
        let (Ok(mut raw), Ok(mut evidence)) = (raw, evidence) else {
            let _ = tokio::fs::remove_file(&raw_temporary).await;
            let _ = tokio::fs::remove_file(&evidence_temporary).await;
            set_test_log_unavailable(summary, "test_log_snapshot_failed");
            return;
        };

        let workspace_text = workspace.to_string_lossy();
        let any_remote_test_log = artifacts.iter().any(|artifact| {
            artifact.kind == ArtifactKind::TestLog
                && artifact.name.ends_with("test.log")
                && !artifact.locally_available
        });
        let mut diagnostics = Vec::new();
        let mut copied_any = false;
        for test in summary
            .tests
            .iter_mut()
            .filter(|test| test.status != TestStatus::Passed)
        {
            if let Some(xml) = artifacts.iter().find(|artifact| {
                artifact.kind == ArtifactKind::TestLog
                    && artifact.name.ends_with("test.xml")
                    && artifact_matches_test(artifact, &test.label)
            }) && let Some(path) = self.validated_artifact_path(workspace, xml).await
            {
                let small_enough = tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|metadata| metadata.len() <= 16 * 1024 * 1024);
                if small_enough
                    && let Ok(contents) = tokio::fs::read_to_string(path).await
                    && let Ok(cases) = parse_test_xml(&contents)
                {
                    test.cases = cases
                        .into_iter()
                        .filter(|case| case.status != TestStatus::Passed)
                        .take(20)
                        .map(|mut case| {
                            case.name = bounded_text(&case.name, 512);
                            case.message =
                                case.message.map(|message| bounded_text(&message, 1_000));
                            case
                        })
                        .collect();
                }
            }

            let matching_logs = artifacts.iter().filter(|artifact| {
                artifact.kind == ArtifactKind::TestLog
                    && artifact.name.ends_with("test.log")
                    && artifact_matches_test(artifact, &test.label)
            });
            let mut saw_artifact = false;
            let mut copied_for_test = false;
            let mut saw_remote = false;
            let mut reducer = TestEvidenceReducer::new(TestEvidenceInput { label: &test.label });
            for log in matching_logs {
                saw_artifact = true;
                if !log.locally_available {
                    saw_remote = true;
                    continue;
                }
                let Some(path) = self.validated_artifact_path(workspace, log).await else {
                    continue;
                };
                let Ok(file) = tokio::fs::File::open(&path).await else {
                    continue;
                };
                let marker = format!("\n===== {} :: {} =====\n", test.label, log.name);
                if raw.write_all(marker.as_bytes()).await.is_err() {
                    continue;
                }
                let mut reader = BufReader::new(file);
                let mut line = Vec::new();
                let mut complete = true;
                loop {
                    line.clear();
                    let read = match reader.read_until(b'\n', &mut line).await {
                        Ok(read) => read,
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    };
                    if read == 0 {
                        break;
                    }
                    if raw.write_all(&line).await.is_err() {
                        complete = false;
                        break;
                    }
                    for visible_line in normalize_terminal_text(&line).lines() {
                        let visible_line = visible_line.trim();
                        if visible_line.is_empty() {
                            continue;
                        }
                        let text = self.redactor.redact_bounded(
                            &visible_line.replace(workspace_text.as_ref(), "<workspace>"),
                            4 * 1024,
                        );
                        reducer.observe_line(&text);
                        let record = EvidenceRecord {
                            label: Some(test.label.clone()),
                            text: format!("[{}] {text}", test.label),
                        };
                        let Ok(mut encoded) = serde_json::to_vec(&record) else {
                            complete = false;
                            break;
                        };
                        encoded.push(b'\n');
                        if evidence.write_all(&encoded).await.is_err() {
                            complete = false;
                            break;
                        }
                    }
                    if !complete {
                        break;
                    }
                }
                reducer.finish_log(complete);
                if complete {
                    copied_for_test = true;
                    copied_any = true;
                }
            }
            if copied_for_test {
                test.test_log_available = true;
                test.test_log_unavailable_reason = None;
                let reduced = reducer.finish();
                if reduced.cases.is_empty() {
                    diagnostics.extend(reduced.diagnostics);
                } else {
                    let previous_cases = std::mem::take(&mut test.cases);
                    let mut cases = reduced.cases;
                    for case in previous_cases {
                        if cases.len() >= 20 {
                            break;
                        }
                        if !cases.iter().any(|current| {
                            current.name == case.name && current.message == case.message
                        }) {
                            cases.push(case);
                        }
                    }
                    test.cases = cases;
                    diagnostics.extend(reduced.diagnostics);
                }
            } else {
                test.test_log_available = false;
                test.test_log_unavailable_reason = Some(
                    if saw_remote || (!saw_artifact && any_remote_test_log) {
                        "remote_test_log_unavailable"
                    } else if saw_artifact {
                        "test_log_outside_allowed_roots_or_unreadable"
                    } else {
                        "test_log_not_found"
                    }
                    .to_owned(),
                );
            }
        }

        let flushed = raw.flush().await.is_ok() && evidence.flush().await.is_ok();
        drop(raw);
        drop(evidence);
        let committed = if copied_any {
            flushed
                && tokio::fs::rename(&raw_temporary, &paths.test_logs_raw)
                    .await
                    .is_ok()
                && tokio::fs::rename(&evidence_temporary, &paths.test_log_evidence)
                    .await
                    .is_ok()
        } else {
            false
        };
        if committed {
            for diagnostic in &diagnostics {
                summary.diagnostics.retain(|existing| {
                    let same_message = existing.message == diagnostic.message;
                    let embedded_located_message = existing.location.is_some()
                        && existing.location == diagnostic.location
                        && diagnostic.message.contains(&existing.message);
                    !((existing.category == DiagnosticCategory::Compilation
                        || (existing.category == diagnostic.category && existing.target.is_none()))
                        && ((same_message
                            && (existing.location == diagnostic.location
                                || existing.location.is_none()))
                            || embedded_located_message))
                });
            }
            summary.diagnostics.extend(diagnostics);
        } else {
            let _ = tokio::fs::remove_file(&raw_temporary).await;
            let _ = tokio::fs::remove_file(&evidence_temporary).await;
            if copied_any {
                set_test_log_unavailable(summary, "test_log_snapshot_failed");
            }
        }
    }
}

/// Console diagnostics keep room for the sanitized 1,000-byte message bound.
const CONSOLE_DIAGNOSTIC_BYTES: usize = 900;
const MAX_LISTED_TARGETS: usize = 50;
const MAX_LISTED_CASES: usize = 20;
const CASE_LISTING_BYTES: usize = 600;
const MAX_TEST_XML_BYTES: u64 = 16 * 1024 * 1024;

/// What the console fallback recovered for a run without BEP test results.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ConsoleTestOutcome {
    /// Test targets that ran and finally failed or timed out. Targets Bazel
    /// never ran (`NO STATUS`) are symptoms of an earlier build failure.
    pub(crate) not_passed: usize,
    /// Test targets known from the console, by line or by footer.
    pub(crate) total: usize,
}

impl InvocationService {
    /// Fills test results, counters, diagnostics, and local log artifacts from
    /// Bazel's console summary when BEP produced no test results.
    pub(crate) async fn apply_console_tests(
        &self,
        workspace: &Path,
        console: &ConsoleTestSummary,
        summary: &mut InvocationSummary,
        artifacts: &mut Vec<Artifact>,
    ) -> Option<ConsoleTestOutcome> {
        let invocation_failed = !summary.success;
        let resolved = console
            .targets
            .iter()
            .filter_map(|target| Some((target, target.final_status(invocation_failed)?)))
            .collect::<Vec<_>>();
        if resolved.is_empty() && console.footer.is_none() {
            return None;
        }

        let mut counts = TestCounts::default();
        let mut ran_without_passing = 0_usize;
        for (target, status) in &resolved {
            if matches!(status, TestStatus::TimedOut | TestStatus::Remote) {
                ran_without_passing += 1;
            }
            match status {
                TestStatus::Passed => counts.passed += 1,
                TestStatus::Failed => counts.failed += 1,
                TestStatus::Flaky => counts.flaky += 1,
                TestStatus::Skipped => counts.skipped += 1,
                TestStatus::TimedOut | TestStatus::Incomplete | TestStatus::Remote => {
                    counts.incomplete += 1;
                }
            }
            summary.tests.push(TestResult {
                label: target.label.clone(),
                status: *status,
                duration_ms: target.duration_ms,
                attempts: target.attempts.max(1),
                shard: None,
                cases: Vec::new(),
                test_log_available: false,
                test_log_unavailable_reason: (*status != TestStatus::Passed)
                    .then(|| "test_log_not_snapshotted".to_owned()),
            });
            if *status != TestStatus::Incomplete
                && let Some(diagnostic) =
                    console_test_diagnostic(target, *status, CONSOLE_DIAGNOSTIC_BYTES)
            {
                summary.diagnostics.push(diagnostic);
            }
        }
        // The bounded console tail can lose per-target lines of a large run;
        // the footer still bounds the counters from below. Bazel's footer
        // counts flaky targets as passing and timeouts as failing; its
        // "skipped" clause covers targets that never ran, which the
        // per-target lines already report as incomplete.
        if let Some(footer) = &console.footer {
            counts.passed = counts
                .passed
                .max(footer.passed.saturating_sub(counts.flaky));
            counts.failed = counts
                .failed
                .max(footer.failed.saturating_sub(ran_without_passing));
        }
        let not_passed = counts.failed + ran_without_passing;
        let total =
            counts.passed + counts.flaky + counts.skipped + counts.failed + counts.incomplete;
        summary.test_counts = counts;

        if summary.targets.is_empty() {
            summary.targets = console
                .targets
                .iter()
                .filter(|target| target.failed_to_build || target.status.is_some())
                .map(|target| TargetResult {
                    label: target.label.clone(),
                    success: !target.failed_to_build,
                })
                .collect();
            summary.target_counts = TargetCounts {
                requested: summary.targets.len(),
                succeeded: summary
                    .targets
                    .iter()
                    .filter(|target| target.success)
                    .count(),
                failed: summary
                    .targets
                    .iter()
                    .filter(|target| !target.success)
                    .count(),
            };
        }

        let mut testlogs_root = resolved.iter().find_map(|(target, _)| {
            let log = target.log_path.as_deref()?.replace('\\', "/");
            let fragment = format!("/testlogs/{}/", label_test_directory(&target.label)?);
            let index = log.find(&fragment)?;
            Some(PathBuf::from(&log[..index + "/testlogs".len()]))
        });
        if testlogs_root.is_none() {
            testlogs_root = tokio::fs::canonicalize(workspace.join("bazel-testlogs"))
                .await
                .ok();
        }
        if let Some(root) = testlogs_root {
            for (target, _) in &resolved {
                if artifacts.iter().any(|artifact| {
                    artifact.kind == ArtifactKind::TestLog
                        && artifact_matches_test(artifact, &target.label)
                }) {
                    continue;
                }
                let Some(relative) = label_test_directory(&target.label) else {
                    continue;
                };
                let directory = root.join(relative);
                for name in ["test.log", "test.xml"] {
                    let path = directory.join(name);
                    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                        artifacts.push(Artifact {
                            name: name.to_owned(),
                            kind: ArtifactKind::TestLog,
                            uri: path.to_string_lossy().into_owned(),
                            size_bytes: None,
                            locally_available: true,
                        });
                    }
                }
            }
        }
        Some(ConsoleTestOutcome { not_passed, total })
    }

    /// Lists the test cases each target reported in `test.xml` for a run that
    /// selected cases with `--test_filter` or `--test_arg`. Returns how many
    /// targets executed no test case.
    pub(crate) async fn list_selected_test_cases(
        &self,
        workspace: &Path,
        selector: &str,
        summary: &mut InvocationSummary,
        artifacts: &[Artifact],
    ) -> usize {
        let mut diagnostics = Vec::new();
        let mut empty_targets = 0_usize;
        for test in summary
            .tests
            .iter_mut()
            .filter(|test| {
                !matches!(
                    test.status,
                    TestStatus::Skipped | TestStatus::Incomplete | TestStatus::Remote
                )
            })
            .take(MAX_LISTED_TARGETS)
        {
            // Shards and repeated runs each write their own test.xml; a single
            // shard that matched nothing does not make the target empty.
            let mut cases = Vec::<bazel_mcp_types::TestCase>::new();
            let mut documents = 0_usize;
            let mut complete = true;
            for xml in artifacts.iter().filter(|artifact| {
                artifact.kind == ArtifactKind::TestLog
                    && artifact.name.ends_with("test.xml")
                    && artifact_matches_test(artifact, &test.label)
            }) {
                documents += 1;
                let Some(path) = self.validated_artifact_path(workspace, xml).await else {
                    complete = false;
                    break;
                };
                let small_enough = tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|metadata| metadata.len() <= MAX_TEST_XML_BYTES);
                let parsed = if small_enough {
                    tokio::fs::read_to_string(path)
                        .await
                        .ok()
                        .and_then(|contents| {
                            parse_reported_test_cases(&contents, &test.label)
                                .ok()
                                .flatten()
                        })
                } else {
                    None
                };
                let Some(parsed) = parsed else {
                    complete = false;
                    break;
                };
                for mut case in parsed {
                    case.name = bounded_text(&case.name, 160);
                    if !cases.iter().any(|current| current.name == case.name) {
                        cases.push(case);
                    }
                }
            }
            // Without every document the case list is unknown, not empty.
            if documents == 0 || !complete {
                continue;
            }
            if executed_case_count(&cases) == 0 {
                empty_targets += 1;
            }
            diagnostics.push(executed_cases_diagnostic(
                &test.label,
                selector,
                &cases,
                CASE_LISTING_BYTES,
            ));
            if test.cases.is_empty() {
                test.cases = cases
                    .into_iter()
                    .take(MAX_LISTED_CASES)
                    .map(|mut case| {
                        case.message = case.message.map(|message| bounded_text(&message, 1_000));
                        case
                    })
                    .collect();
            }
        }
        summary.diagnostics.extend(diagnostics);
        empty_targets
    }
}

/// The selector that limits which test cases run, if the invocation has one.
pub(crate) fn test_case_selector(arguments: &[String]) -> Option<String> {
    let mut filter = None;
    let mut test_arguments = Vec::new();
    let mut iterator = arguments.iter();
    while let Some(argument) = iterator.next() {
        if argument == "--" {
            break;
        }
        for (flag, is_filter) in [("--test_filter", true), ("--test_arg", false)] {
            let value = if argument == flag {
                iterator.next().map(String::as_str)
            } else {
                argument
                    .strip_prefix(flag)
                    .and_then(|rest| rest.strip_prefix('='))
            };
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                continue;
            };
            if is_filter {
                // The last --test_filter wins, as it does in Bazel.
                filter = Some(format!("--test_filter={value}"));
            } else {
                test_arguments.push(format!("--test_arg={value}"));
            }
            break;
        }
    }
    filter
        .or_else(|| (!test_arguments.is_empty()).then(|| test_arguments.join(" ")))
        .map(|selector| bounded_text(&selector, 200))
}

/// `pkg/name` under `bazel-testlogs` for a main-repository label.
fn label_test_directory(label: &str) -> Option<String> {
    let label = label
        .strip_prefix("@@//")
        .or_else(|| label.strip_prefix("@//"))
        .or_else(|| label.strip_prefix("//"))?;
    let (package, target) = label
        .split_once(':')
        .unwrap_or_else(|| (label, label.rsplit('/').next().unwrap_or(label)));
    if target.is_empty() || label.split(['/', ':']).any(|part| part == "..") {
        return None;
    }
    Some(if package.is_empty() {
        target.to_owned()
    } else {
        format!("{package}/{target}")
    })
}

pub(crate) fn artifact_matches_test(artifact: &bazel_mcp_types::Artifact, label: &str) -> bool {
    let label = label.rsplit_once("//").map_or(label, |(_, label)| label);
    let (package, target) = label
        .split_once(':')
        .map_or(("", label.trim_start_matches("//")), |(package, target)| {
            (package.trim_start_matches("//"), target)
        });
    let fragment = if package.is_empty() {
        format!("/testlogs/{target}/")
    } else {
        format!("/testlogs/{package}/{target}/")
    };
    artifact.uri.replace('\\', "/").contains(&fragment)
}

fn set_test_log_unavailable(summary: &mut bazel_mcp_types::InvocationSummary, reason: &str) {
    for test in summary
        .tests
        .iter_mut()
        .filter(|test| test.status != TestStatus::Passed)
    {
        test.test_log_available = false;
        test.test_log_unavailable_reason = Some(reason.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::{label_test_directory, test_case_selector};

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn selector_prefers_the_last_test_filter_and_falls_back_to_test_args() {
        assert_eq!(test_case_selector(&arguments(&["//pkg:t"])), None);
        assert_eq!(
            test_case_selector(&arguments(&[
                "--test_filter=First",
                "--test_arg=-v",
                "--test_filter",
                "Second",
                "//pkg:t",
            ]))
            .as_deref(),
            Some("--test_filter=Second")
        );
        assert_eq!(
            test_case_selector(&arguments(&[
                "--test_arg=-test.run=TestA",
                "--test_arg",
                "-v"
            ]))
            .as_deref(),
            Some("--test_arg=-test.run=TestA --test_arg=-v")
        );
        assert_eq!(test_case_selector(&arguments(&["--test_filter="])), None);
        assert_eq!(
            test_case_selector(&arguments(&["--", "--test_filter=Program"])),
            None
        );
        assert_eq!(
            test_case_selector(&arguments(&["--test_filtering=x"])),
            None
        );
    }

    #[test]
    fn maps_main_repository_labels_to_testlog_directories() {
        assert_eq!(
            label_test_directory("//pkg/sub:t").as_deref(),
            Some("pkg/sub/t")
        );
        assert_eq!(label_test_directory("@@//:t").as_deref(), Some("t"));
        assert_eq!(
            label_test_directory("//pkg/sub").as_deref(),
            Some("pkg/sub/sub")
        );
        assert_eq!(label_test_directory("@other//pkg:t"), None);
        assert_eq!(label_test_directory("//pkg:../../etc"), None);
    }
}
