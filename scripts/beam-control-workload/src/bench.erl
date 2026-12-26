-module(bench).

-export([
    run/0,
    run/1,
    run_phase/2,
    default_config/0,
    cpu_loop/2,
    shifted_cpu_loop/2,
    normal_nif_phase/2,
    dirty_cpu_phase/2,
    dirty_io_phase/1,
    alloc_phase/1,
    mailbox_phase/1,
    receive_phase/1,
    ets_phase/1,
    noop_phase/1,
    format_report/1,
    xorshift64/1
]).

-define(MASK64, 16#ffffffffffffffff).
-define(DEFAULT_SEED, 16#0123456789abcdef).
-define(GOLDEN_MULT, 16#9e3779b97f4a7c15).

default_config() ->
    #{
        seed => ?DEFAULT_SEED,
        cpu_rounds => 40000,
        normal_nif_rounds => 10000,
        dirty_cpu_rounds => 200000,
        dirty_io_ms => 15,
        alloc_count => 512,
        alloc_bytes => 128,
        mailbox_count => 200,
        receive_ms => 20,
        ets_rows => 256,
        warmup => 1,
        repetitions => 1,
        variant => baseline,
        phases => [cpu, normal_nif, dirty_cpu, dirty_io, alloc, mailbox, 'receive', ets]
    }.

run() ->
    Config = default_config(),
    Report = run(Config),
    io:format("~s~n", [format_report(Report)]),
    ok.

run(ConfigOverrides) when is_map(ConfigOverrides) ->
    Config = maps:merge(default_config(), ConfigOverrides),
    Warmup = maps:get(warmup, Config),
    Reps = maps:get(repetitions, Config),
    Phases = maps:get(phases, Config),
    _ = [run_phases_once(Phases, Config) || _ <- lists:seq(1, Warmup)],
    Runs = [run_phases_once(Phases, Config) || _ <- lists:seq(1, Reps)],
    #{
        target => #{
            otp_release => erlang:system_info(otp_release),
            erts_version => erlang:system_info(version),
            os_pid => list_to_integer(os:getpid()),
            schedulers_online => erlang:system_info(schedulers_online),
            dirty_cpu_schedulers_online => erlang:system_info(dirty_cpu_schedulers_online),
            dirty_io_schedulers => erlang:system_info(dirty_io_schedulers)
        },
        variant => maps:get(variant, Config),
        seed => maps:get(seed, Config),
        warmup => Warmup,
        repetitions => Reps,
        runs => Runs
    }.

run_phases_once(Phases, Config) ->
    Barrier = self(),
    ReadyPid = spawn_link(fun() ->
        Barrier ! {ready, self()},
        receive
            go -> Barrier ! {go_ack, self()}
        end
    end),
    receive
        {ready, ReadyPid} -> ok
    after 2000 ->
        error(barrier_ready_timeout)
    end,
    ReadyPid ! go,
    receive
        {go_ack, ReadyPid} -> ok
    after 2000 ->
        error(barrier_go_timeout)
    end,
    Results = [run_phase(Phase, Config) || Phase <- Phases],
    TotalChecksum = lists:foldl(
        fun(#{checksum := C}, Acc) -> xorshift64(Acc bxor C) end,
        maps:get(seed, Config),
        Results
    ),
    #{
        total_checksum => TotalChecksum,
        phases => Results
    }.

run_phase(Phase, Config) ->
    Seed = maps:get(seed, Config),
    Variant = maps:get(variant, Config),
    StartNs = erlang:monotonic_time(nanosecond),
    {Work, Checksum, Extra} = execute_phase(Phase, Variant, Seed, Config),
    EndNs = erlang:monotonic_time(nanosecond),
    #{
        phase => Phase,
        variant => Variant,
        start_ns => StartNs,
        end_ns => EndNs,
        duration_ns => EndNs - StartNs,
        work_count => Work,
        checksum => Checksum,
        extra => Extra
    }.

execute_phase(cpu, noop, Seed, _Config) ->
    {0, Seed, #{note => noop_variant}};
execute_phase(cpu, shifted, Seed, Config) ->
    Rounds = maps:get(cpu_rounds, Config),
    {Rounds, shifted_cpu_loop(Seed, Rounds), #{hotspot => shifted}};
execute_phase(cpu, _Variant, Seed, Config) ->
    Rounds = maps:get(cpu_rounds, Config),
    {Rounds, cpu_loop(Seed, Rounds), #{hotspot => baseline}};
execute_phase(normal_nif, noop, Seed, _Config) ->
    {0, beam_control_nif:noop(Seed), #{note => noop_variant}};
execute_phase(normal_nif, _Variant, Seed, Config) ->
    Rounds = maps:get(normal_nif_rounds, Config),
    {Rounds, normal_nif_phase(Seed, Rounds), #{}};
execute_phase(dirty_cpu, noop, Seed, _Config) ->
    {0, beam_control_nif:noop(Seed), #{note => noop_variant}};
execute_phase(dirty_cpu, _Variant, Seed, Config) ->
    Rounds = maps:get(dirty_cpu_rounds, Config),
    {Rounds, dirty_cpu_phase(Seed, Rounds), #{}};
execute_phase(dirty_io, noop, Seed, _Config) ->
    {0, Seed, #{note => noop_variant}};
execute_phase(dirty_io, _Variant, _Seed, Config) ->
    Millis = maps:get(dirty_io_ms, Config),
    {Millis, dirty_io_phase(Millis), #{requested_ms => Millis}};
execute_phase(alloc, _Variant, _Seed, Config) ->
    Count = maps:get(alloc_count, Config),
    Bytes = maps:get(alloc_bytes, Config),
    alloc_phase(#{count => Count, bytes => Bytes});
execute_phase(mailbox, _Variant, _Seed, Config) ->
    Count = maps:get(mailbox_count, Config),
    mailbox_phase(Count);
execute_phase('receive', _Variant, _Seed, Config) ->
    Millis = maps:get(receive_ms, Config),
    receive_phase(Millis);
execute_phase(ets, _Variant, _Seed, Config) ->
    Rows = maps:get(ets_rows, Config),
    ets_phase(Rows);
execute_phase(noop, _Variant, Seed, _Config) ->
    {0, noop_phase(Seed), #{}}.

%% Non-tail recursive wrapper keeps `cpu_loop/2` visible on stack samples.
cpu_loop(State, 0) ->
    State;
cpu_loop(State, N) when N > 0 ->
    Next = xorshift64(State bxor ((N * ?GOLDEN_MULT) band ?MASK64)),
    cpu_non_tail_wrap(cpu_loop(Next, N - 1)).

cpu_non_tail_wrap(Value) ->
    (Value + 0) band ?MASK64.

shifted_cpu_loop(State, 0) ->
    State;
shifted_cpu_loop(State, N) when N > 0 ->
    Next = xorshift64(State bxor (((N + 17) * ?GOLDEN_MULT) band ?MASK64)),
    shifted_non_tail_wrap(shifted_cpu_loop(Next, N - 1)).

shifted_non_tail_wrap(Value) ->
    (Value bxor 16#55aa55aa55aa55aa) band ?MASK64.

normal_nif_phase(Seed, Rounds) ->
    beam_control_nif:normal_step(Seed, Rounds).

dirty_cpu_phase(Seed, Rounds) ->
    beam_control_nif:dirty_cpu(Seed, Rounds).

dirty_io_phase(Millis) ->
    beam_control_nif:dirty_io_sleep(Millis).

noop_phase(Seed) ->
    beam_control_nif:noop(Seed).

alloc_phase(#{count := Count, bytes := Bytes}) ->
    Refc = [binary:copy(<<I:8>>, Bytes) || I <- lists:seq(1, Count)],
    RetainedBytes = lists:foldl(fun(B, Acc) -> Acc + byte_size(B) end, 0, Refc),
    {Count, RetainedBytes, #{retained_bytes => RetainedBytes, bytes_each => Bytes}}.

mailbox_phase(Count) ->
    Parent = self(),
    Ref = make_ref(),
    Worker = spawn_link(fun() ->
        receive
            {drain, Ref} ->
                Drained = drain_messages(0),
                Parent ! {drained, Ref, Drained}
        end
    end),
    [Worker ! {msg, I} || I <- lists:seq(1, Count)],
    {message_queue_len, PeakLen} = process_info(Worker, message_queue_len),
    Worker ! {drain, Ref},
    receive
        {drained, Ref, Drained} ->
            {Drained, Drained, #{observed_queue_len => PeakLen}}
    after 5000 ->
        exit(Worker, kill),
        error(mailbox_drain_timeout)
    end.

drain_messages(Acc) ->
    receive
        {msg, _} -> drain_messages(Acc + 1)
    after 0 ->
        Acc
    end.

receive_phase(Millis) ->
    Start = erlang:monotonic_time(millisecond),
    receive
        never_sent_marker -> ok
    after Millis ->
        ok
    end,
    Elapsed = erlang:monotonic_time(millisecond) - Start,
    {Millis, Millis, #{requested_ms => Millis, elapsed_ms => Elapsed}}.

ets_phase(Rows) ->
    Tab = ets:new(beam_control_ets, [set, private]),
    try
        [ets:insert(Tab, {I, binary:copy(<<I:8>>, 64)}) || I <- lists:seq(1, Rows)],
        Size = ets:info(Tab, size),
        MemoryWords = ets:info(Tab, memory),
        {Size, Size, #{ets_rows => Size, memory_words => MemoryWords}}
    after
        ets:delete(Tab)
    end.

xorshift64(0) ->
    xorshift64(?GOLDEN_MULT);
xorshift64(X0) ->
    X1 = (X0 bxor ((X0 bsl 13) band ?MASK64)) band ?MASK64,
    X2 = (X1 bxor (X1 bsr 7)) band ?MASK64,
    (X2 bxor ((X2 bsl 17) band ?MASK64)) band ?MASK64.

format_report(#{
    target := Target,
    variant := Variant,
    seed := Seed,
    warmup := Warmup,
    repetitions := Reps,
    runs := Runs
}) ->
    #{
        otp_release := Otp,
        erts_version := Erts,
        os_pid := OsPid,
        schedulers_online := Sched,
        dirty_cpu_schedulers_online := DirtyCpu,
        dirty_io_schedulers := DirtyIo
    } = Target,
    Header = io_lib:format(
        "{\"type\":\"summary\",\"otp\":\"~s\",\"erts\":\"~s\",\"os_pid\":~B,"
        "\"schedulers\":~B,\"dirty_cpu\":~B,\"dirty_io\":~B,"
        "\"variant\":\"~s\",\"seed\":~B,\"warmup\":~B,\"repetitions\":~B,\"runs\":~B}",
        [Otp, Erts, OsPid, Sched, DirtyCpu, DirtyIo, Variant, Seed, Warmup, Reps, length(Runs)]
    ),
    Lines = lists:flatmap(
        fun(#{total_checksum := Total, phases := Phases}) ->
            PhaseLines = [
                io_lib:format(
                    "{\"type\":\"phase\",\"phase\":\"~s\",\"variant\":\"~s\","
                    "\"start_ns\":~B,\"end_ns\":~B,\"duration_ns\":~B,"
                    "\"work_count\":~B,\"checksum\":~B}",
                    [P, V, S, E, D, W, C]
                )
                || #{
                    phase := P,
                    variant := V,
                    start_ns := S,
                    end_ns := E,
                    duration_ns := D,
                    work_count := W,
                    checksum := C
                } <- Phases
            ],
            PhaseLines ++ [io_lib:format("{\"type\":\"run_end\",\"total_checksum\":~B}", [Total])]
        end,
        Runs
    ),
    lists:flatten(lists:join("\n", [Header | Lines])).
