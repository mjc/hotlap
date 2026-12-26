-module(hotlap_beam).

%% Opt-in, zero-network, bounded-lifecycle BEAM runtime exporter for Hot Lap.
%% Emits schema_version=1 JSONL sidecar records with:
%%   - header (node/exec incarnation, OTP/ERTS/JIT flags, schedulers, clock)
%%   - process_sample (bounded processes + stack depth, reductions, mailbox gauge)
%%   - scheduler_msacc (optional microstate accounting grouped by scheduler class)
%%   - memory_snapshot (ERTS memory categories + GC counters)
%%   - ets_snapshot (bounded ETS table sizes and memory words)
%%   - footer (sample count and dropped process count)
%%
%% Safety guarantees:
%%   - No global tracing, no fprof, no distribution, no cookie discovery.
%%   - Never dumps unbounded process_info(Pid, binary) by default.
%%   - Bounded by max_procs, max_stack_depth, max_ets, max_samples, and duration_ms.

-export([
    start/1,
    start/2,
    stop/1,
    snapshot/1,
    run_with/3,
    default_opts/0
]).

-define(SCHEMA_VERSION, 1).

default_opts() ->
    #{
        interval_ms => 10,
        duration_ms => 30000,
        max_samples => 500,
        max_procs => 64,
        max_stack_depth => 24,
        max_ets => 32,
        enable_msacc => true
    }.

start(OutPath) ->
    start(OutPath, #{}).

start(OutPath, OptOverrides) when is_map(OptOverrides) ->
    Opts = maps:merge(default_opts(), OptOverrides),
    EnableMsacc = maps:get(enable_msacc, Opts),
    MsaccStarted =
        case EnableMsacc of
            true ->
                try
                    msacc:start(),
                    msacc:reset(),
                    true
                catch
                    _:_ -> false
                end;
            false ->
                false
        end,
    ExecInc = make_exec_incarnation(),
    Parent = self(),
    Ref = make_ref(),
    IntervalMs = max(1, maps:get(interval_ms, Opts)),
    DurationMs = max(1, maps:get(duration_ms, Opts)),
    MaxSamples = max(1, maps:get(max_samples, Opts)),
    Collector = spawn(fun() ->
        case file:open(OutPath, [write, raw, binary, delayed_write]) of
            {ok, Io} ->
                ok = write_header(Io, ExecInc),
                Deadline = erlang:monotonic_time(millisecond) + DurationMs,
                Parent ! {ready, Ref, ok},
                loop(#{
                    io => Io,
                    exec_inc => ExecInc,
                    opts => Opts,
                    msacc => MsaccStarted,
                    interval_ms => IntervalMs,
                    deadline_ms => Deadline,
                    max_samples => MaxSamples,
                    samples => 0,
                    dropped_procs => 0,
                    parent => Parent,
                    ref => Ref
                });
            {error, Reason} ->
                Parent ! {ready, Ref, {error, Reason}}
        end
    end),
    receive
        {ready, Ref, ok} ->
            {ok, #{
                collector => Collector,
                ref => Ref,
                msacc => MsaccStarted,
                exec_inc => ExecInc
            }};
        {ready, Ref, {error, Reason}} ->
            {error, Reason}
    after 5000 ->
        exit(Collector, kill),
        {error, start_timeout}
    end.

snapshot(#{collector := Collector, ref := Ref}) ->
    Collector ! {snapshot_now, self(), Ref},
    receive
        {snapshot_done, Ref} -> ok
    after 5000 ->
        {error, snapshot_timeout}
    end.

stop(#{collector := Collector, ref := Ref, msacc := MsaccStarted}) ->
    Collector ! {stop, self(), Ref},
    Summary =
        receive
            {stopped, Ref, Info} -> Info
        after 5000 ->
            exit(Collector, kill),
            #{samples => 0, dropped_procs => 0, timed_out => true}
        end,
    _ =
        case MsaccStarted of
            true ->
                try
                    msacc:stop()
                catch
                    _:_ -> ok
                end;
            false ->
                ok
        end,
    {ok, Summary}.

run_with(OutPath, Opts, Fun) when is_function(Fun, 0) ->
    {ok, Handle} = start(OutPath, Opts),
    try
        Result = Fun(),
        _ = snapshot(Handle),
        Result
    after
        _ = stop(Handle)
    end.

loop(State = #{
    interval_ms := IntervalMs,
    deadline_ms := Deadline,
    max_samples := MaxSamples,
    samples := Samples
}) ->
    Now = erlang:monotonic_time(millisecond),
    case Now >= Deadline orelse Samples >= MaxSamples of
        true ->
            wait_for_stop(State);
        false ->
            receive
                {stop, From, Ref} ->
                    State1 = emit_tick(State),
                    Summary = #{
                        samples => maps:get(samples, State1),
                        dropped_procs => maps:get(dropped_procs, State1)
                    },
                    finish_io(maps:get(io, State1), Summary),
                    From ! {stopped, Ref, Summary},
                    ok;
                {snapshot_now, From, Ref} ->
                    State1 = emit_tick(State),
                    From ! {snapshot_done, Ref},
                    loop(State1)
            after IntervalMs ->
                State1 = emit_tick(State),
                loop(State1)
            end
    end.

wait_for_stop(State) ->
    receive
        {snapshot_now, From, Ref} ->
            From ! {snapshot_done, Ref},
            wait_for_stop(State);
        {stop, From, Ref} ->
            Summary = #{
                samples => maps:get(samples, State),
                dropped_procs => maps:get(dropped_procs, State)
            },
            finish_io(maps:get(io, State), Summary),
            From ! {stopped, Ref, Summary},
            ok
    end.

finish_io(Io, Summary) ->
    _ = write_footer(Io, Summary),
    _ = file:sync(Io),
    _ = file:close(Io),
    ok.

emit_tick(State = #{
    io := Io,
    exec_inc := ExecInc,
    opts := Opts,
    msacc := MsaccStarted,
    samples := Samples,
    dropped_procs := Dropped
}) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    MaxProcs = max(1, maps:get(max_procs, Opts)),
    MaxDepth = max(1, maps:get(max_stack_depth, Opts)),
    MaxEts = max(1, maps:get(max_ets, Opts)),
    NewDropped = emit_processes(Io, ExecInc, MonoNs, MaxProcs, MaxDepth),
    emit_memory(Io, ExecInc, MonoNs),
    emit_ets(Io, ExecInc, MonoNs, MaxEts),
    case MsaccStarted of
        true -> emit_msacc(Io, ExecInc, MonoNs);
        false -> ok
    end,
    State#{samples => Samples + 1, dropped_procs => Dropped + NewDropped}.

make_exec_incarnation() ->
    OsPid = os:getpid(),
    StartNs = erlang:system_time(nanosecond),
    lists:flatten(io_lib:format("beam-~s-~B", [OsPid, StartNs])).

write_header(Io, ExecInc) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    Otp = erlang:system_info(otp_release),
    Erts = erlang:system_info(version),
    OsPid = list_to_integer(os:getpid()),
    Sched = erlang:system_info(schedulers_online),
    DirtyCpu = erlang:system_info(dirty_cpu_schedulers_online),
    DirtyIo = erlang:system_info(dirty_io_schedulers),
    JitInfo =
        case erlang:system_info(emu_flavor) of
            jit -> <<"jit">>;
            Other -> list_to_binary(atom_to_list(Other))
        end,
    NodeStr = atom_to_list(node()),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"header\",\"exec_incarnation\":\"~s\","
        "\"node\":\"~s\",\"os_pid\":~B,\"otp_release\":\"~s\",\"erts_version\":\"~s\","
        "\"jit_mode\":\"~s\",\"schedulers\":~B,\"dirty_cpu\":~B,\"dirty_io\":~B,"
        "\"monotonic_ns\":~B}\n",
        [
            ?SCHEMA_VERSION,
            esc(ExecInc),
            esc(NodeStr),
            OsPid,
            esc(Otp),
            esc(Erts),
            JitInfo,
            Sched,
            DirtyCpu,
            DirtyIo,
            MonoNs
        ]
    ),
    file:write(Io, Line).

emit_processes(Io, ExecInc, MonoNs, MaxProcs, MaxDepth) ->
    Self = self(),
    AllProcs = [P || P <- erlang:processes(), P =/= Self],
    Total = length(AllProcs),
    Selected = lists:sublist(AllProcs, MaxProcs),
    Dropped = max(0, Total - length(Selected)),
    lists:foreach(
        fun(Pid) ->
            case process_info(Pid, [
                registered_name,
                initial_call,
                current_function,
                reductions,
                message_queue_len,
                memory,
                status,
                current_stacktrace
            ]) of
                undefined ->
                    ok;
                Info ->
                    emit_one_process(Io, ExecInc, MonoNs, Pid, Info, MaxDepth)
            end
        end,
        Selected
    ),
    Dropped.

emit_one_process(Io, ExecInc, MonoNs, Pid, Info, MaxDepth) ->
    RegName =
        case proplists:get_value(registered_name, Info, []) of
            [] -> "";
            Name when is_atom(Name) -> atom_to_list(Name);
            _ -> ""
        end,
    InitMfa = fmt_mfa(proplists:get_value(initial_call, Info, undefined)),
    CurMfa = fmt_mfa(proplists:get_value(current_function, Info, undefined)),
    Reds = proplists:get_value(reductions, Info, 0),
    Mql = proplists:get_value(message_queue_len, Info, 0),
    Mem = proplists:get_value(memory, Info, 0),
    Status = atom_to_list(proplists:get_value(status, Info, unknown)),
    StackRaw = proplists:get_value(current_stacktrace, Info, []),
    StackTrim = lists:sublist(StackRaw, MaxDepth),
    StackJson = format_string_array([fmt_stack_item(Item) || Item <- StackTrim]),
    PidStr = pid_to_list(Pid),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"process_sample\",\"exec_incarnation\":\"~s\","
        "\"monotonic_ns\":~B,\"pid\":\"~s\",\"registered_name\":\"~s\","
        "\"initial_call\":\"~s\",\"current_function\":\"~s\",\"reductions\":~B,"
        "\"message_queue_len\":~B,\"memory_bytes\":~B,\"status\":\"~s\",\"stack\":~s}\n",
        [
            ?SCHEMA_VERSION,
            esc(ExecInc),
            MonoNs,
            esc(PidStr),
            esc(RegName),
            esc(InitMfa),
            esc(CurMfa),
            Reds,
            Mql,
            Mem,
            esc(Status),
            StackJson
        ]
    ),
    _ = file:write(Io, Line),
    ok.

emit_memory(Io, ExecInc, MonoNs) ->
    Mem = erlang:memory(),
    {GcCount, GcWords, _} = erlang:statistics(garbage_collection),
    Total = proplists:get_value(total, Mem, 0),
    Procs = proplists:get_value(processes, Mem, 0),
    System = proplists:get_value(system, Mem, 0),
    Atom = proplists:get_value(atom, Mem, 0),
    Binary = proplists:get_value(binary, Mem, 0),
    Code = proplists:get_value(code, Mem, 0),
    Ets = proplists:get_value(ets, Mem, 0),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"memory_snapshot\",\"exec_incarnation\":\"~s\","
        "\"monotonic_ns\":~B,\"total\":~B,\"processes\":~B,\"system\":~B,"
        "\"atom\":~B,\"binary\":~B,\"code\":~B,\"ets\":~B,"
        "\"gc_count\":~B,\"gc_words\":~B}\n",
        [
            ?SCHEMA_VERSION,
            esc(ExecInc),
            MonoNs,
            Total,
            Procs,
            System,
            Atom,
            Binary,
            Code,
            Ets,
            GcCount,
            GcWords
        ]
    ),
    _ = file:write(Io, Line),
    ok.

emit_ets(Io, ExecInc, MonoNs, MaxEts) ->
    Tabs = lists:sublist(ets:all(), MaxEts),
    lists:foreach(
        fun(Tab) ->
            try
                Name = ets:info(Tab, name),
                Size = ets:info(Tab, size),
                Words = ets:info(Tab, memory),
                case {Name, Size, Words} of
                    {undefined, _, _} -> ok;
                    {_, undefined, _} -> ok;
                    {_, _, undefined} -> ok;
                    _ ->
                        Line = io_lib:format(
                            "{\"schema_version\":~B,\"kind\":\"ets_snapshot\","
                            "\"exec_incarnation\":\"~s\",\"monotonic_ns\":~B,"
                            "\"table\":\"~s\",\"size\":~B,\"memory_words\":~B}\n",
                            [
                                ?SCHEMA_VERSION,
                                esc(ExecInc),
                                MonoNs,
                                esc(atom_to_list(Name)),
                                Size,
                                Words
                            ]
                        ),
                        _ = file:write(Io, Line)
                end
            catch
                _:_ -> ok
            end
        end,
        Tabs
    ).

emit_msacc(Io, ExecInc, MonoNs) ->
    try
        Stats = msacc:stats(),
        lists:foreach(
            fun(#{type := Type, id := Id, counters := Counters}) ->
                Class =
                    case Type of
                        normal -> "normal";
                        scheduler -> "normal";
                        dirty_cpu_scheduler -> "dirty_cpu";
                        dirty_io_scheduler -> "dirty_io";
                        aux -> "aux";
                        async -> "aux";
                        _ -> "unknown"
                    end,
                Busy =
                    maps:get(emulator, Counters, 0) +
                    maps:get(gc, Counters, 0) +
                    maps:get(gc_fullsweep, Counters, 0) +
                    maps:get(nif, Counters, 0) +
                    maps:get(bif, Counters, 0) +
                    maps:get(ets, Counters, 0) +
                    maps:get(port, Counters, 0),
                Wait = maps:get(sleep, Counters, 0),
                Aux = maps:get(aux, Counters, 0),
                Gc = maps:get(gc, Counters, 0) + maps:get(gc_fullsweep, Counters, 0),
                Nif = maps:get(nif, Counters, 0),
                Line = io_lib:format(
                    "{\"schema_version\":~B,\"kind\":\"scheduler_msacc\","
                    "\"exec_incarnation\":\"~s\",\"monotonic_ns\":~B,"
                    "\"scheduler_class\":\"~s\",\"scheduler_id\":~B,"
                    "\"busy\":~B,\"wait\":~B,\"aux\":~B,\"gc\":~B,\"nif\":~B}\n",
                    [?SCHEMA_VERSION, esc(ExecInc), MonoNs, Class, Id, Busy, Wait, Aux, Gc, Nif]
                ),
                _ = file:write(Io, Line)
            end,
            Stats
        )
    catch
        _:_ -> ok
    end.

write_footer(Io, Summary) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    Samples = maps:get(samples, Summary, 0),
    Dropped = maps:get(dropped_procs, Summary, 0),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"footer\",\"monotonic_ns\":~B,"
        "\"samples_emitted\":~B,\"dropped_procs\":~B}\n",
        [?SCHEMA_VERSION, MonoNs, Samples, Dropped]
    ),
    file:write(Io, Line).

fmt_mfa({M, F, A}) when is_atom(M), is_atom(F), is_integer(A) ->
    lists:flatten(io_lib:format("~s:~s/~B", [atom_to_list(M), atom_to_list(F), A]));
fmt_mfa(_) ->
    "unknown".

fmt_stack_item({M, F, A, _Loc}) when is_atom(M), is_atom(F), is_integer(A) ->
    fmt_mfa({M, F, A});
fmt_stack_item({M, F, Args, _Loc}) when is_atom(M), is_atom(F), is_list(Args) ->
    fmt_mfa({M, F, length(Args)});
fmt_stack_item(Other) ->
    fmt_mfa(Other).

format_string_array(Items) ->
    Quoted = [io_lib:format("\"~s\"", [esc(Item)]) || Item <- Items],
    ["[", lists:join(",", Quoted), "]"].

esc(Value) when is_binary(Value) ->
    esc(unicode:characters_to_list(Value));
esc(Value) when is_atom(Value) ->
    esc(atom_to_list(Value));
esc(Value) when is_list(Value) ->
    lists:flatmap(
        fun
            ($\\) -> "\\\\";
            ($") -> "\\\"";
            ($\n) -> "\\n";
            ($\r) -> "\\r";
            ($\t) -> "\\t";
            (C) when is_integer(C), C < 16#20 ->
                lists:flatten(io_lib:format("\\u~4.16.0b", [C]));
            (C) when is_integer(C) -> [C];
            (_) -> "?"
        end,
        Value
    ).
