use pyroclast::flamegraph::analysis::parse_flamegraph;
const INPUT: &str = "tests/fixtures/xctrace/cpu-profile-xcode27.xml";

#[test]
fn replay_native_export_in_memory_and_through_streaming_cli() {
    let args = ["pyroclast", "plumbing", "fold", "--xctrace-pid", "7", INPUT];
    let result = pyroclast::run_cli(args).unwrap();
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    assert!(
        result
            .stdout
            .lines()
            .any(|s| s == "start;main;hot_loop 1519988")
    );
    let mut bytes = Vec::new();
    assert_eq!(
        pyroclast::run_cli_to_writers(args, &mut bytes, Vec::new()).unwrap(),
        0
    );
    assert_eq!(bytes, result.stdout.as_bytes());
    let root = tempfile::tempdir().unwrap();
    let svg = root.path().join("test.svg");
    let result = pyroclast::run_cli([
        "pyroclast",
        "plumbing",
        "flamegraph",
        "--xctrace-pid",
        "7",
        INPUT,
        "--title",
        "Native CPU",
        "-o",
        svg.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    let text = std::fs::read_to_string(svg).unwrap();
    assert!(text.contains("Native CPU") && text.contains("cycles"));
    assert_eq!(parse_flamegraph(&text).unwrap().total_samples, 2_024_198);
}

#[test]
fn replay_fails_on_unmatched_pid_or_perf_only_controls() {
    for args in [
        vec!["--xctrace-pid", "8"],
        vec!["--xctrace-pid", "7", "--no-inline"],
    ] {
        let result = pyroclast::run_cli(
            ["pyroclast", "plumbing", "fold", INPUT]
                .into_iter()
                .chain(args),
        );
        assert!(result.is_err() || result.unwrap().exit_code != 0);
    }
}
