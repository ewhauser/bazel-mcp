//! Selection of the bounded evidence copied into an invocation's first result.

use bazel_mcp_types::QueryRow;

/// Approximate per-row cost of the `ordinal` field and row framing in the
/// encoded result.
const QUERY_ROW_OVERHEAD_BYTES: usize = 24;

/// Keeps the leading query rows that fit the summary's byte budget.
pub(crate) fn query_sample_within(mut rows: Vec<QueryRow>, maximum_bytes: usize) -> Vec<QueryRow> {
    let mut used = 0_usize;
    let kept = rows
        .iter()
        .take_while(|row| {
            used = used
                .saturating_add(row.value.len())
                .saturating_add(QUERY_ROW_OVERHEAD_BYTES);
            used <= maximum_bytes
        })
        .count();
    rows.truncate(kept);
    rows
}

/// Bazel prints this immediately before it replaces itself with the program.
const RUN_COMMAND_LINE_MARKER: &str = "INFO: Running command line:";

/// Non-empty lines of a launched program's output without Bazel's own status
/// lines, which otherwise crowd the program out of a short tail.
///
/// Everything up to Bazel's `Running command line` marker belongs to the
/// build, so status and progress lines there are dropped by prefix. After the
/// marker, or when the bounded tail no longer contains it, the text is the
/// program's and only Bazel's unmistakable end-of-build lines are dropped.
pub(crate) fn program_output_lines(text: &str) -> Vec<&str> {
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let build_lines = lines
        .iter()
        .rposition(|line| line.starts_with(RUN_COMMAND_LINE_MARKER))
        .map_or(0, |marker| marker + 1);
    lines
        .into_iter()
        .enumerate()
        .filter(|(index, line)| {
            if *index < build_lines {
                !is_bazel_build_status_line(line)
            } else {
                !is_bazel_build_footer_line(line)
            }
        })
        .map(|(_, line)| line)
        .collect()
}

fn is_bazel_build_status_line(line: &str) -> bool {
    let line = line.trim_start();
    [
        "INFO: ",
        "Loading:",
        "Analyzing:",
        "Computing main repo mapping:",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || is_bazel_progress_line(line)
}

/// Matches Bazel's `[12 / 34] action` progress lines.
fn is_bazel_progress_line(line: &str) -> bool {
    let Some((counts, _)) = line.strip_prefix('[').and_then(|rest| rest.split_once(']')) else {
        return false;
    };
    counts.split_once(" / ").is_some_and(|(done, total)| {
        let numeric = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b',')
        };
        numeric(done) && numeric(total)
    })
}

fn is_bazel_build_footer_line(line: &str) -> bool {
    [
        "INFO: Elapsed time:",
        "INFO: Build completed",
        "INFO: Analyzed ",
        "INFO: Found ",
        RUN_COMMAND_LINE_MARKER,
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || line
            .strip_prefix("INFO: ")
            .and_then(|rest| rest.split_once(' '))
            .is_some_and(|(count, rest)| {
                !count.is_empty()
                    && count.bytes().all(|byte| byte.is_ascii_digit())
                    && rest.starts_with("process")
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(values: &[&str]) -> Vec<QueryRow> {
        values
            .iter()
            .zip(0_u64..)
            .map(|(value, ordinal)| QueryRow {
                ordinal,
                value: (*value).to_owned(),
            })
            .collect()
    }

    #[test]
    fn query_sample_keeps_leading_rows_within_the_byte_budget() {
        let sample = rows(&["//pkg:first", "//pkg:second", "//pkg:third"]);
        assert_eq!(query_sample_within(sample.clone(), usize::MAX), sample);

        let budget = 2 * ("//pkg:second".len() + QUERY_ROW_OVERHEAD_BYTES);
        let kept = query_sample_within(sample, budget);
        assert_eq!(
            kept.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(query_sample_within(rows(&["//pkg:first"]), 8).is_empty());
    }

    #[test]
    fn bazel_status_before_the_launch_marker_is_dropped() {
        let text = "\
Computing main repo mapping:
Loading: 0 packages loaded
Analyzing: target //cmd:example (1 packages loaded, 0 targets configured)
INFO: Analyzed target //cmd:example (0 packages loaded, 0 targets configured).
[12 / 34] Compiling cmd/example.cc
WARNING: build warning worth keeping
INFO: Found 1 target...
Target //cmd:example up-to-date:
  bazel-bin/cmd/example
INFO: Elapsed time: 0.312s, Critical Path: 0.01s
INFO: 1 process: 1 internal.
INFO: Build completed successfully, 1 total action
INFO: Running command line: bazel-bin/cmd/example

first program line
INFO: the program's own log line
[1 / 2] the program's own bracketed line
";
        assert_eq!(
            program_output_lines(text),
            [
                "WARNING: build warning worth keeping",
                "Target //cmd:example up-to-date:",
                "  bazel-bin/cmd/example",
                "first program line",
                "INFO: the program's own log line",
                "[1 / 2] the program's own bracketed line",
            ]
        );
    }

    #[test]
    fn only_unmistakable_bazel_footers_are_dropped_without_a_launch_marker() {
        let text = "\
INFO: Elapsed time: 0.312s, Critical Path: 0.01s
INFO: 12 processes: 4 internal, 8 darwin-sandbox.
INFO: Build completed successfully, 13 total actions
INFO: server listening on :8080
Loading: configuration from disk
INFO: 12 widgets processed
";
        assert_eq!(
            program_output_lines(text),
            [
                "INFO: server listening on :8080",
                "Loading: configuration from disk",
                "INFO: 12 widgets processed",
            ]
        );
    }

    #[test]
    fn output_that_is_only_bazel_status_yields_no_program_lines() {
        let text = "INFO: Build completed successfully, 1 total action\nINFO: Running command line: bazel-bin/cmd/example\n";
        assert!(program_output_lines(text).is_empty());
    }
}
