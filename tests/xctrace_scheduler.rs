use hotlap::parsers::xctrace::{parse_thread_states, parse_thread_states_with_stacks};

#[test]
fn reconciles_launch_suspension_sleep_wake_exit_interrupted_and_concurrent_waits() {
    // TID 11: zero-origin launch suspension (900), launch wake Runnable (15), Running (100),
    //         true sleep Blocked (1000), wake delay Runnable (50), Running (200),
    //         terminal-adjacent Blocked (40), Terminated (500).
    // TID 12: Unknown pre-spawn (1015), spawn Runnable (25), Running (60),
    //         concurrent Blocked (700) entirely within TID 11's sleep (1100..1800),
    //         no subsequent interval (capture ended / interrupted while blocked).
    // PID 99: unrelated process must be excluded from every counter.
    let xml = r#"<table>
        <row><start-time>0</start-time><thread id="t11"><tid>11</tid><process id="p"><pid>42</pid></process></thread><thread-state id="b">Blocked</thread-state><duration>900</duration><process ref="p"/></row>
        <row><start-time>900</start-time><thread ref="t11"/><thread-state id="ru">Runnable</thread-state><duration>15</duration><process ref="p"/></row>
        <row><start-time>915</start-time><thread ref="t11"/><thread-state id="rn">Running</thread-state><duration>100</duration><process ref="p"/></row>
        <row><start-time>1015</start-time><thread ref="t11"/><thread-state ref="b"/><duration>1000</duration><process ref="p"/></row>
        <row><start-time>2015</start-time><thread ref="t11"/><thread-state ref="ru"/><duration>50</duration><process ref="p"/></row>
        <row><start-time>2065</start-time><thread ref="t11"/><thread-state ref="rn"/><duration>200</duration><process ref="p"/></row>
        <row><start-time>2265</start-time><thread ref="t11"/><thread-state ref="b"/><duration>40</duration><process ref="p"/></row>
        <row><start-time>2305</start-time><thread ref="t11"/><thread-state id="term">Terminated</thread-state><duration>500</duration><process ref="p"/></row>

        <row><start-time>0</start-time><thread id="t12"><tid>12</tid><process ref="p"/></thread><thread-state>Unknown</thread-state><duration>1015</duration><process ref="p"/></row>
        <row><start-time>1015</start-time><thread ref="t12"/><thread-state ref="ru"/><duration>25</duration><process ref="p"/></row>
        <row><start-time>1040</start-time><thread ref="t12"/><thread-state ref="rn"/><duration>60</duration><process ref="p"/></row>
        <row><start-time>1100</start-time><thread ref="t12"/><thread-state ref="b"/><duration>700</duration><process ref="p"/></row>

        <row><start-time>500</start-time><thread><tid>77</tid><process id="other"><pid>99</pid></process></thread><thread-state ref="b"/><duration>999999</duration><process ref="other"/></row>
    </table>"#;

    let states = parse_thread_states(xml, 42).unwrap();
    assert_eq!(states.target_pid, 42);
    assert_eq!(states.weight_unit, "nanoseconds");
    assert_eq!(states.total_blocked_ns, 1740);

    let b = &states.boundaries;
    assert_eq!(b.unit, "nanoseconds");
    assert_eq!(b.raw_blocked.ns, 2640);
    assert_eq!(b.raw_blocked.intervals, 4);
    assert_eq!(b.excluded_zero_origin_blocked.ns, 900);
    assert_eq!(b.excluded_zero_origin_blocked.intervals, 1);
    assert_ne!(b.excluded_zero_origin_blocked.reason, "");
    assert_eq!(b.excluded_unknown.ns, 1015);
    assert_eq!(b.excluded_unknown.intervals, 1);
    assert_ne!(b.excluded_unknown.reason, "");
    assert_eq!(b.excluded_terminated.ns, 500);
    assert_eq!(b.excluded_terminated.intervals, 1);
    assert_ne!(b.excluded_terminated.reason, "");

    assert_eq!(b.charged_blocked.ns, 1740);
    assert_eq!(b.charged_blocked.intervals, 3);
    assert_eq!(
        b.raw_blocked.ns,
        b.excluded_zero_origin_blocked.ns + b.charged_blocked.ns
    );

    assert_eq!(b.terminal_blocked.ns, 40);
    assert_eq!(b.terminal_blocked.intervals, 1);
    assert_eq!(b.capture_end_blocked.ns, 700);
    assert_eq!(b.capture_end_blocked.intervals, 1);
    assert_eq!(b.unresumed_blocked.ns, 740);
    assert_eq!(b.unresumed_blocked.intervals, 2);

    assert_eq!(b.runnable.ns, 90);
    assert_eq!(b.runnable.intervals, 3);
    assert_eq!(b.wake_delay_runnable.ns, 50);
    assert_eq!(b.wake_delay_runnable.intervals, 1);

    // Summed thread blocked (1740) exceeds wall union (1100..1800 U 1015..2015 U 2265..2305 = 1040)
    // by 700 ns of concurrent wait overlap.
    assert_eq!(b.summed_thread_blocked_ns, 1740);
    assert_eq!(b.wall_blocked_union_ns, 1040);
    assert_eq!(b.blocked_concurrency_overlap_ns, 700);
    assert_eq!(b.trace_window_ns, 2805);
    // The trace continues for 500 ns after the final thread exits.
    assert_eq!(b.active_span_ns, 1405);

    let t11 = states.threads.iter().find(|t| t.tid == 11).unwrap();
    assert_eq!(t11.raw_blocked_ns, 1940);
    assert_eq!(t11.excluded_zero_origin_blocked_ns, 900);
    assert_eq!(t11.blocked_ns, 1040);
    assert_eq!(t11.terminal_blocked_ns, 40);
    assert_eq!(t11.capture_end_blocked_ns, 0);
    assert_eq!(t11.wake_delay_runnable_ns, 50);
    assert_eq!(t11.runnable_ns, 65);
    assert_eq!(t11.terminated_ns, 500);

    let t12 = states.threads.iter().find(|t| t.tid == 12).unwrap();
    assert_eq!(t12.blocked_ns, 700);
    assert_eq!(t12.capture_end_blocked_ns, 700);
    assert_eq!(t12.unknown_ns, 1015);
    assert_eq!(t12.runnable_ns, 25);

    let text = states.text();
    assert!(text.contains("raw blocked: 2640 ns"));
    assert!(text.contains("excluded zero-origin launch suspension: 900 ns"));
    assert!(text.contains("charged blocked (summed across threads): 1740 ns"));
    assert!(text.contains("wall blocked union: 1040 ns"));
    assert!(text.contains("unresumed blocked: 740 ns"));
    assert!(text.contains("runnable: 90 ns"));
    assert!(text.contains("wake delay"));
    assert!(text.contains("active span: 1405 ns"));
}

#[test]
fn active_span_includes_running_at_zero_and_ignores_unobserved_edges() {
    let xml = r#"<table>
        <row><start-time>0</start-time><thread id="t"><tid>11</tid></thread><thread-state>Running</thread-state><duration>120</duration><process id="p"><pid>42</pid></process></row>
        <row><start-time>120</start-time><thread ref="t"/><thread-state>Unknown</thread-state><duration>80</duration><process ref="p"/></row>
    </table>"#;
    let b = parse_thread_states(xml, 42).unwrap().boundaries;
    assert_eq!(b.trace_window_ns, 200);
    assert_eq!(b.active_span_ns, 120);
    for state in ["Blocked", "Unknown", "Terminated"] {
        let inactive = xml.replace("Running", state);
        let b = parse_thread_states(&inactive, 42).unwrap().boundaries;
        assert_eq!(b.active_span_ns, 0);
    }
}

#[test]
fn rejects_mismatched_thread_and_process_pid_in_thread_state() {
    let xml = r"<table>
        <row>
            <start-time>100</start-time>
            <thread><tid>11</tid><process><pid>99</pid></process></thread>
            <thread-state>Blocked</thread-state>
            <duration>50</duration>
            <process><pid>42</pid></process>
        </row>
    </table>";
    let err = parse_thread_states(xml, 42).unwrap_err();
    assert!(err.contains("mismatch"), "{err}");
}

#[test]
fn joins_verified_switch_out_stacks_and_handles_unmatched_conflicts_and_collisions() {
    // 6 post-origin Blocked intervals on PID 42:
    // 1. tid 11 start 1000 dur 500: consistent Blocked switch-out (__ulock_wait;main;start)
    //    PLUS switch-in marker row (sentinel state/backtrace) -> ignored, attributed ONCE (500).
    // 2. tid 11 start 2000 dur 300: duplicate identical Blocked switch-out collision -> attributed ONCE (300),
    //    duplicate_switch_out_collisions == 1.
    // 3. tid 11 start 3000 dur 200: conflicting stack collision (two different Blocked stacks) -> unattributed conflict_stack (200).
    // 4. tid 11 start 4000 dur 100: state conflict (switch-out says Runnable, not Blocked) -> unattributed conflict_state (100).
    // 5. tid 11 start 5000 dur 150: Blocked switch-out with sentinel/empty stack -> unattributed missing_stack (150).
    // 6. tid 11 start 6000 dur 250: no switch-out row for tid 11 (only wrong tid 12 and wrong pid 99) -> unattributed no_sample (250).
    // Zero-origin Blocked (9000) is excluded and must not be joined even if a sample exists at time 0.
    let ts_xml = r#"<table>
        <row><start-time>0</start-time><thread id="t11"><tid>11</tid><process id="p"><pid>42</pid></process></thread><thread-state id="b">Blocked</thread-state><duration>9000</duration><process ref="p"/></row>
        <row><start-time>1000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>500</duration><process ref="p"/></row>
        <row><start-time>2000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>300</duration><process ref="p"/></row>
        <row><start-time>3000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>200</duration><process ref="p"/></row>
        <row><start-time>4000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>100</duration><process ref="p"/></row>
        <row><start-time>5000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>150</duration><process ref="p"/></row>
        <row><start-time>6000</start-time><thread ref="t11"/><thread-state ref="b"/><duration>250</duration><process ref="p"/></row>
    </table>"#;

    let cs_xml = r#"<trace-query-result><node><schema name="context-switch-sample"/>
        <row><event-time>0</event-time><thread id="t11"><tid>11</tid><process id="p"><pid>42</pid></process></thread><process ref="p"/><core>0</core><thread-state>Blocked</thread-state><tagged-backtrace><frame name="dyld_start"/></tagged-backtrace></row>

        <row><event-time>1000</event-time><thread ref="t11"/><process ref="p"/><core>1</core><sentinel/><sentinel/></row>
        <row><event-time>1000</event-time><thread ref="t11"/><process ref="p"/><core>1</core><thread-state id="b">Blocked</thread-state><tagged-backtrace id="ulock"><frame name="__ulock_wait"/><frame name="main"/><frame name="start"/></tagged-backtrace></row>

        <row><event-time>2000</event-time><thread ref="t11"/><process ref="p"/><core>2</core><thread-state ref="b"/><tagged-backtrace ref="ulock"/></row>
        <row><event-time>2000</event-time><thread ref="t11"/><process ref="p"/><core>2</core><thread-state ref="b"/><tagged-backtrace><frame name="__ulock_wait"/><frame name="main"/><frame name="start"/></tagged-backtrace></row>

        <row><event-time>3000</event-time><thread ref="t11"/><process ref="p"/><core>3</core><thread-state ref="b"/><tagged-backtrace ref="ulock"/></row>
        <row><event-time>3000</event-time><thread ref="t11"/><process ref="p"/><core>3</core><thread-state ref="b"/><tagged-backtrace><frame name="read"/><frame name="main"/><frame name="start"/></tagged-backtrace></row>

        <row><event-time>4000</event-time><thread ref="t11"/><process ref="p"/><core>4</core><thread-state>Runnable</thread-state><tagged-backtrace><frame name="other"/><frame name="start"/></tagged-backtrace></row>

        <row><event-time>5000</event-time><thread ref="t11"/><process ref="p"/><core>5</core><thread-state ref="b"/><sentinel/></row>

        <row><event-time>6000</event-time><thread><tid>12</tid><process ref="p"/></thread><process ref="p"/><core>6</core><thread-state ref="b"/><tagged-backtrace><frame name="wrong_tid"/></tagged-backtrace></row>
        <row><event-time>6000</event-time><thread><tid>11</tid><process id="p99"><pid>99</pid></process></thread><process ref="p99"/><core>6</core><thread-state ref="b"/><tagged-backtrace><frame name="wrong_pid"/></tagged-backtrace></row>
    </node></trace-query-result>"#;

    let states = parse_thread_states_with_stacks(ts_xml, cs_xml, 42).unwrap();
    assert_eq!(states.total_blocked_ns, 1500);
    let report = states.blocked_stacks.as_ref().unwrap();
    assert_eq!(report.unit, "nanoseconds");
    assert_eq!(report.frame_scope, "user");
    assert!(report.frame_scope_note.contains("kernel"));

    assert_eq!(report.attributed_ns, 800);
    assert_eq!(report.attributed_intervals, 2);
    assert_eq!(report.unattributed_ns, 700);
    assert_eq!(report.unattributed_intervals, 4);
    assert_eq!(report.unmatched_no_sample.ns, 250);
    assert_eq!(report.unmatched_no_sample.intervals, 1);
    assert_eq!(report.unmatched_missing_stack.ns, 150);
    assert_eq!(report.unmatched_missing_stack.intervals, 1);
    assert_eq!(report.conflicting_state.ns, 100);
    assert_eq!(report.conflicting_state.intervals, 1);
    assert_eq!(report.conflicting_stack.ns, 200);
    assert_eq!(report.conflicting_stack.intervals, 1);
    assert_eq!(report.duplicate_switch_out_collisions, 1);
    assert_eq!(report.folded_total_ns, 1500);

    let folded_sum: u64 = report
        .folded
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
        .sum();
    assert_eq!(folded_sum, 1500);
    assert!(
        report
            .folded
            .lines()
            .any(|l| l == "start;main;__ulock_wait 800")
    );
    assert!(
        report
            .folded
            .lines()
            .any(|l| l == "[unmatched:no_sample] 250")
    );
    assert!(
        report
            .folded
            .lines()
            .any(|l| l == "[unmatched:missing_stack] 150")
    );
    assert!(report.folded.lines().any(|l| l == "[conflict:state] 100"));
    assert!(report.folded.lines().any(|l| l == "[conflict:stack] 200"));
    assert!(!report.folded.contains("dyld_start"));
    assert!(!report.folded.contains("wrong_tid"));
    assert!(!report.folded.contains("wrong_pid"));

    let text = states.text();
    assert!(text.contains("attributed blocked: 800 ns"));
    assert!(text.contains("unattributed blocked: 700 ns"));
    assert!(text.contains("frame scope: user"));
}

#[test]
fn treats_mixed_blocked_and_sentinel_stack_collision_as_conflict() {
    let ts_xml = r#"<table>
        <row><start-time>100</start-time><thread id="t1"><tid>1</tid><process id="p"><pid>7</pid></process></thread><thread-state>Blocked</thread-state><duration>400</duration><process ref="p"/></row>
        <row><start-time>500</start-time><thread ref="t1"/><thread-state>Blocked</thread-state><duration>300</duration><process ref="p"/></row>
    </table>"#;
    let cs_xml = r#"<table>
        <row><event-time>100</event-time><thread id="t1"><tid>1</tid><process id="p"><pid>7</pid></process></thread><process ref="p"/><thread-state>Blocked</thread-state><tagged-backtrace><frame name="work"/></tagged-backtrace></row>
        <row><event-time>100</event-time><thread ref="t1"/><process ref="p"/><thread-state>Blocked</thread-state><sentinel/></row>
        <row><event-time>500</event-time><thread ref="t1"/><process ref="p"/><sentinel/><tagged-backtrace><frame name="suspect"/></tagged-backtrace></row>
    </table>"#;

    let states = parse_thread_states_with_stacks(ts_xml, cs_xml, 7).unwrap();
    let report = states.blocked_stacks.as_ref().unwrap();
    assert_eq!(report.attributed_ns, 0);
    assert_eq!(report.conflicting_stack.ns, 400);
    assert_eq!(report.conflicting_state.ns, 300);
    assert_eq!(report.folded_total_ns, 700);
}

#[test]
fn excludes_idle_thread_state_without_charging_blocked_or_unknown() {
    let xml = r#"<table>
        <row><start-time>0</start-time><thread id="t1"><tid>1</tid><process id="p"><pid>77</pid></process></thread><thread-state>Idle</thread-state><duration>500</duration><process ref="p"/></row>
        <row><start-time>500</start-time><thread ref="t1"/><thread-state>Running</thread-state><duration>120</duration><process ref="p"/></row>
        <row><start-time>620</start-time><thread ref="t1"/><thread-state>Blocked</thread-state><duration>300</duration><process ref="p"/></row>
        <row><start-time>920</start-time><thread ref="t1"/><thread-state>Idle</thread-state><duration>200</duration><process ref="p"/></row>
    </table>"#;

    let states = parse_thread_states(xml, 77).unwrap();
    assert_eq!(states.total_blocked_ns, 300);
    assert_eq!(states.boundaries.excluded_idle.ns, 700);
    assert_eq!(states.boundaries.excluded_idle.intervals, 2);
    assert_eq!(states.boundaries.excluded_unknown.ns, 0);
    assert_eq!(states.boundaries.active_span_ns, 420);
    assert_eq!(states.threads[0].idle_ns, 700);
    assert!(
        states
            .text()
            .contains("excluded idle: 700 ns (2 intervals; idle_thread_state)")
    );
}
