#![cfg(unix)]

//! Agent-mode CLI results carry wider first-result bounds than `bazel.run`,
//! because the ephemeral store leaves nothing to inspect afterwards.

use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

const FAKE_BAZEL: &str = r#"#!/bin/sh
if [ "${1:-}" = "--version" ]; then
  printf 'bazel 9.1.0\n'
  exit 0
fi
for arg in "$@"; do
  if [ "$arg" = query ]; then
    i=1
    while [ "$i" -le 40 ]; do
      printf '//services/example:target_%s\n' "$i"
      i=$((i + 1))
    done
    exit 0
  fi
done
exit 9
"#;

fn bazel_mcp_binary() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_BIN_EXE_bazel-mcp"));
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir().unwrap().join(path)
    }
}

#[test]
fn query_prints_every_row_that_fits_instead_of_a_three_row_sample() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let fake_bazel = root.path().join("real-bazel");
    let config = root.path().join("config.toml");
    let temporary_root = root.path().join("temporary");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&temporary_root).unwrap();
    fs::write(workspace.join("MODULE.bazel"), "module(name='agent_cli')\n").unwrap();
    fs::write(&fake_bazel, FAKE_BAZEL).unwrap();
    fs::set_permissions(&fake_bazel, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        &config,
        format!(
            "allowed_roots = [{workspace:?}]\nbazel_executable = {fake_bazel:?}\nresult_encoding = \"text\"\n"
        ),
    )
    .unwrap();

    let output = Command::new(bazel_mcp_binary())
        .current_dir(&workspace)
        .env("BAZEL_MCP_CONFIG", &config)
        .env("BAZEL_MCP_MODE", "agent")
        .env("TMPDIR", &temporary_root)
        .env_remove("BAZEL_MCP_LOG")
        .args(["query", "//..."])
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len() <= 8 * 1024 + 1);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["query_result_count"], 40);
    let sample = value["query_sample"].as_array().unwrap();
    assert_eq!(sample.len(), 40);
    assert_eq!(sample[39]["value"], "//services/example:target_40");
    assert_eq!(fs::read_dir(&temporary_root).unwrap().count(), 0);
}
