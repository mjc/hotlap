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
%%   - Refc-binary metadata is opt-in. OTP returns a full metadata list per BIF
%%     call. The number of calls and the retained entries are capped.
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
        max_bytes => 64 * 1024 * 1024,
        enable_msacc => false,
        enable_refc_binary_holders => false,
        max_refc_binary_processes => 16,
        max_refc_binary_entries_per_process => 32,
        max_refc_binary_entries_per_tick => 256
    }.

start(OutPath) ->
    start(OutPath, #{}).

start(OutPath, OptOverrides) when is_map(OptOverrides) ->
    Opts = maps:merge(default_opts(), OptOverrides),
    Parent = self(),
    Ref = make_ref(),
    {Pid, Monitor} = spawn_monitor(fun() ->
        Result = try collect(OutPath, Opts, Parent, Ref)
        catch
            error:{badmatch, {error, Reason}} -> {error, Reason};
            Class:Reason -> {error, {Class, Reason}}
        end,
        Parent ! {closed, Ref, Result}
    end),
    receive
        {ready, Ref} ->
            erlang:demonitor(Monitor, [flush]),
            {ok, #{collector => Pid, ref => Ref}};
        {closed, Ref, Error} ->
            erlang:demonitor(Monitor, [flush]),
            Error;
        {'DOWN', Monitor, process, Pid, Reason} -> {error, Reason}
    after 5000 ->
        Pid ! {stop, Ref},
        erlang:demonitor(Monitor, [flush]),
        {error, start_timeout}
    end.

collect(OutPath, Opts, Parent, Ref) ->
    {ok, File} = file:open(OutPath, [write, raw, binary, exclusive, {mode, 8#600}]),
    with_close(fun() ->
        ok = file:change_mode(OutPath, 8#600),
        MaxBytes = min(maps:get(max_bytes, Opts), 64 * 1024 * 1024),
        Io = {File, counters:new(2, []), MaxBytes},
        ExecInc = make_exec_incarnation(),
        ok = write_header(Io, ExecInc),
        State = #{
            io => Io, exec_inc => ExecInc, opts => Opts,
            holder_mask => holder_mask(Opts),
            interval_ms => max(1, maps:get(interval_ms, Opts)),
            deadline_ms => erlang:monotonic_time(millisecond) + max(1, maps:get(duration_ms, Opts)),
            max_samples => max(1, maps:get(max_samples, Opts)),
            samples => 0, dropped_procs => 0,
            parent => Parent, parent_monitor => erlang:monitor(process, Parent), ref => Ref
        },
        Owned = maps:get(enable_msacc, Opts) andalso not erlang:system_flag(microstate_accounting, true),
        Final = try
            Parent ! {ready, Ref},
            loop(State)
        after
            case Owned of true -> erlang:system_flag(microstate_accounting, false); false -> ok end
        end,
        Summary = maps:with([samples, dropped_procs], Final),
        ok = write_footer(Io, Summary#{exec_inc => ExecInc}),
        ok = file:sync(File),
        {ok, Summary}
    end, fun() -> file:close(File) end).

with_close(Work, Close) ->
    try Work() of
        Result ->
            ok = Close(),
            Result
    catch
        Class:Reason:Stack ->
            _ = try Close() catch _:_ -> ok end,
            erlang:raise(Class, Reason, Stack)
    end.

write_row({File, Counts, MaxBytes}, Line) ->
    Bytes = iolist_size(Line),
    counters:add(Counts, 1, Bytes),
    counters:add(Counts, 2, 1),
    case Bytes =< 262144 andalso counters:get(Counts, 1) =< MaxBytes
        andalso counters:get(Counts, 2) =< 200000 of
        true -> ok = file:write(File, Line);
        false -> error(output_limit)
    end.

snapshot(#{collector := Collector, ref := Ref}) ->
    Monitor = erlang:monitor(process, Collector),
    Collector ! {snapshot_now, self(), Ref},
    try
        receive
            {snapshot_done, Ref} -> ok;
            {'DOWN', Monitor, process, Collector, _} -> {error, closed}
        after 5000 -> {error, snapshot_timeout}
        end
    after
        erlang:demonitor(Monitor, [flush])
    end.

stop(#{collector := Collector, ref := Ref}) ->
    Monitor = erlang:monitor(process, Collector),
    Collector ! {stop, Ref},
    try
        receive
            {closed, Ref, Result} -> Result;
            {'DOWN', Monitor, process, Collector, _} -> {error, closed}
        after 5000 -> {error, stop_timeout}
        end
    after
        erlang:demonitor(Monitor, [flush])
    end.

run_with(OutPath, Opts, Fun) when is_function(Fun, 0) ->
    {ok, Handle} = start(OutPath, Opts),
    try
        Result = Fun(),
        _ = snapshot(Handle),
        Result
    after
        _ = stop(Handle)
    end.

loop(State = #{interval_ms := Interval, deadline_ms := Deadline, ref := Ref,
        parent_monitor := Monitor, samples := Samples, max_samples := Max}) ->
    Left = Deadline - erlang:monotonic_time(millisecond),
    case Left =< 0 orelse Samples >= Max of
        true -> State;
        false ->
            receive
                {'DOWN', Monitor, process, _, _} -> State;
                {stop, Ref} -> State;
                {snapshot_now, From, Ref} ->
                    Next = emit_tick(State),
                    From ! {snapshot_done, Ref},
                    loop(Next)
            after min(Interval, Left) ->
                case erlang:monotonic_time(millisecond) >= Deadline of
                    true -> State;
                    false -> loop(emit_tick(State))
                end
            end
    end.

emit_tick(State = #{
    io := Io,
    exec_inc := ExecInc,
    opts := Opts,
    samples := Samples,
    dropped_procs := Dropped,
    holder_mask := HolderMask
}) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    MaxProcs = max(1, maps:get(max_procs, Opts)),
    MaxDepth = max(1, maps:get(max_stack_depth, Opts)),
    MaxEts = max(1, maps:get(max_ets, Opts)),
    {NewDropped, Selected, Total} =
        emit_processes(Io, ExecInc, MonoNs, MaxProcs, MaxDepth, Samples),
    Holders = binary_holders(HolderMask, Selected, Total, Opts),
    emit_memory(Io, ExecInc, MonoNs, Holders),
    emit_ets(Io, ExecInc, MonoNs, MaxEts),
    case maps:get(enable_msacc, Opts, false) of
        true -> emit_msacc(Io, ExecInc, MonoNs);
        false -> ok
    end,
    State#{samples => Samples + 1, dropped_procs => Dropped + NewDropped}.

make_exec_incarnation() ->
    OsPid = os:getpid(),
    StartNs = erlang:system_time(nanosecond),
    lists:flatten(io_lib:format("beam-~s-~B", [OsPid, StartNs])).

platform_name() ->
    case os:type() of
        {unix, linux} -> "linux";
        {unix, darwin} -> "macos";
        {unix, Other} -> atom_to_list(Other);
        {Family, Name} -> atom_to_list(Family) ++ "-" ++ atom_to_list(Name)
    end.

allocator_evidence() ->
    try
        Sizes = erlang:system_info({allocator_sizes, binary_alloc}),
        {Blocks, Carriers} = allocator_totals(Sizes, 0, 0),
        [",\"block_bytes\":", integer_to_list(Blocks),
            ",\"carrier_bytes\":", integer_to_list(Carriers)]
    catch
        _:_ -> ""
    end.

allocator_totals({blocks, Allocators}, Blocks, Carriers) when is_list(Allocators) ->
    allocator_totals(Allocators, Blocks, Carriers);
allocator_totals({carriers_size, Current, _Used, _Allocated}, Blocks, Carriers)
        when is_integer(Current) ->
    {Blocks, Carriers + Current};
allocator_totals({carriers_size, Current, _Allocated}, Blocks, Carriers)
    when is_integer(Current) ->
    {Blocks, Carriers + Current};
allocator_totals({size, Current, _Used, _Allocated}, Blocks, Carriers)
        when is_integer(Current) ->
    {Blocks + Current, Carriers};
allocator_totals([Head | Tail], Blocks, Carriers) ->
    {B1, C1} = allocator_totals(Head, Blocks, Carriers),
    allocator_totals(Tail, B1, C1);
allocator_totals([], Blocks, Carriers) ->
    {Blocks, Carriers};
allocator_totals(Tuple, Blocks, Carriers) when is_tuple(Tuple) ->
    allocator_totals(tuple_to_list(Tuple), Blocks, Carriers);
allocator_totals(_, Blocks, Carriers) ->
    {Blocks, Carriers}.

write_header(Io, ExecInc) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    SystemNs = erlang:system_time(nanosecond),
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
    Platform = platform_name(),
    Architecture = erlang:system_info(system_architecture),
    WordBytes = erlang:system_info(wordsize),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"header\",\"exec_incarnation\":\"~s\","
        "\"node\":\"~s\",\"os_pid\":~B,\"otp_release\":\"~s\",\"erts_version\":\"~s\","
        "\"platform\":\"~s\",\"architecture\":\"~s\",\"word_size_bytes\":~B,"
        "\"jit_mode\":\"~s\",\"schedulers\":~B,\"dirty_cpu\":~B,\"dirty_io\":~B,"
        "\"monotonic_ns\":~B,\"system_time_ns\":~B}\n",
        [
            ?SCHEMA_VERSION,
            esc(ExecInc),
            esc(NodeStr),
            OsPid,
            esc(Otp),
            esc(Erts),
            esc(Platform),
            esc(Architecture),
            WordBytes,
            JitInfo,
            Sched,
            DirtyCpu,
            DirtyIo,
            MonoNs,
            SystemNs
        ]
    ),
    write_row(Io, Line).

emit_processes(Io, ExecInc, MonoNs, MaxProcs, MaxDepth, Samples) ->
    Self = self(),
    AllProcs = [P || P <- erlang:processes(), P =/= Self],
    Total = length(AllProcs),
    Offset = (Samples * MaxProcs) rem max(1, Total),
    {Prefix, Rest} = lists:split(Offset, AllProcs),
    Selected = lists:sublist(Rest ++ Prefix, MaxProcs),
    Dropped = max(0, Total - length(Selected)),
    LostProcs = lists:foldl(
        fun(Pid, Lost) ->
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
                    Lost + 1;
                Info ->
                    emit_one_process(Io, ExecInc, MonoNs, Pid, Info, MaxDepth),
                    Lost
            end
        end,
        Dropped, Selected
    ),
    {LostProcs, Selected, Total}.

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
    _ = write_row(Io, Line),
    ok.

holder_mask(#{enable_refc_binary_holders := false}) -> disabled;
holder_mask(#{enable_refc_binary_holders := true}) -> rand:uniform(1 bsl 64) - 1.

binary_holders(disabled, _Selected, _Total, _Opts) -> "";
binary_holders(Mask, Selected, Total, Opts) ->
    ProcessCap = max(0, min(64, maps:get(max_refc_binary_processes, Opts))),
    PerProcess = max(0, min(128, maps:get(max_refc_binary_entries_per_process, Opts))),
    PerTick = max(0, min(512, maps:get(max_refc_binary_entries_per_tick, Opts))),
    Pids = lists:sublist(Selected, ProcessCap),
    {Entries, Skipped, Truncated, Omitted, _Left} = lists:foldl(
        fun
            (_, {Rows, Skip, Trim, Drop, 0}) -> {Rows, Skip + 1, Trim, Drop, 0};
            (_, {Rows, Skip, Trim, Drop, Left}) when PerProcess =:= 0 ->
                {Rows, Skip + 1, Trim, Drop, Left};
            (Pid, {Rows, Skip, Trim, Drop, Left}) ->
                case process_info(Pid, binary) of
                    undefined -> {Rows, Skip + 1, Trim, Drop, Left};
                    {binary, Binaries} ->
                        Kept = lists:sublist(Binaries, min(PerProcess, Left)),
                        Count = length(Kept),
                        Missing = length(Binaries) - Count,
                        PidStr = pid_to_list(Pid),
                        NewRows = [
                            io_lib:format("{\"id\":\"~B\",\"pid\":\"~s\",\"bytes\":~B}",
                                [Id bxor Mask, PidStr, Size])
                            || {Id, Size, _RefCount} <- Kept
                        ],
                        {Rows ++ NewRows, Skip, Trim + min(1, Missing), Drop + Missing, Left - Count}
                end
        end,
        {[], Total - length(Pids), 0, 0, PerTick},
        Pids
    ),
    io_lib:format(",\"refc_binary_holders\":{\"entries\":[~s],"
        "\"skipped_processes\":~B,\"truncated_processes\":~B,\"truncated_entries\":~B}",
        [lists:join(",", Entries), Skipped, Truncated, Omitted]).

emit_memory(Io, ExecInc, MonoNs, Holders) ->
    Mem = erlang:memory(),
    AllocatorEvidence = allocator_evidence(),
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
        "\"gc_count\":~B,\"gc_words\":~B~s~s}\n",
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
            GcWords,
            AllocatorEvidence,
            Holders
        ]
    ),
    _ = write_row(Io, Line),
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
                        _ = write_row(Io, Line)
                end
            catch
                error:badarg -> ok
            end
        end,
        Tabs
    ).

emit_msacc(Io, ExecInc, MonoNs) ->
    Stats = erlang:statistics(microstate_accounting),
        lists:foreach(
            fun(#{type := Type, id := Id, counters := Counters}) ->
                Class =
                    case Type of
                        normal -> "normal";
                        scheduler -> "normal";
                        dirty_cpu_scheduler -> "dirty_cpu";
                        dirty_io_scheduler -> "dirty_io";
                        poll -> "poll";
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
                _ = write_row(Io, Line)
            end,
            Stats
        ).

write_footer(Io, Summary) ->
    MonoNs = erlang:monotonic_time(nanosecond),
    SystemNs = erlang:system_time(nanosecond),
    ExecInc = maps:get(exec_inc, Summary, "unknown"),
    OsPid = list_to_integer(os:getpid()),
    Samples = maps:get(samples, Summary, 0),
    Dropped = maps:get(dropped_procs, Summary, 0),
    Line = io_lib:format(
        "{\"schema_version\":~B,\"kind\":\"footer\",\"exec_incarnation\":\"~s\","
        "\"os_pid\":~B,\"monotonic_ns\":~B,\"system_time_ns\":~B,"
        "\"samples_emitted\":~B,\"dropped_procs\":~B}\n",
        [?SCHEMA_VERSION, esc(ExecInc), OsPid, MonoNs, SystemNs, Samples, Dropped]
    ),
    write_row(Io, Line).

fmt_mfa({M, F, A}) when is_atom(M), is_atom(F), is_integer(A) ->
    lists:flatten(io_lib:format("~ts:~ts/~B", [mfa_atom(M), mfa_atom(F), A]));
fmt_mfa(_) ->
    "unknown".

%% Keep the ordinary Elixir display, but quote atoms that can change where
%% the reader splits module and function or interprets a quoted atom.
mfa_atom(Atom) ->
    Name = atom_to_list(Atom),
    case lists:member($:, Name) orelse lists:member($', Name) of
        true -> io_lib:format("~tw", [Atom]);
        false -> Name
    end.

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
            (C) when is_integer(C) -> binary_to_list(unicode:characters_to_binary([C]));
            (_) -> "?"
        end,
        Value
    ).

-ifdef(TEST).
-include_lib("eunit/include/eunit.hrl").

close_preserves_first_io_error_test() ->
    lists:foreach(fun(Error) ->
        ?assertError({badmatch, {error, Error}},
            with_close(fun() -> erlang:error({badmatch, {error, Error}}) end,
                fun() -> self() ! closed, {error, eio} end)),
        receive closed -> ok after 0 -> ?assert(false) end
    end, [enospc, einval]),
    ?assertError({badmatch, {error, eio}},
        with_close(fun() -> ok end, fun() -> {error, eio} end)).
shared_binary_metadata_and_release_test() ->
    PidA = spawn(fun test_holder/0),
    PidB = spawn(fun test_holder/0),
    Parent = self(),
    try
        share_test_binary(PidA, PidB, Parent),
        {binary, [{Id, 4096, _}]} = process_info(PidA, binary),
        {binary, [{Id, 4096, _}]} = process_info(PidB, binary),
        Opts = default_opts(),
        Pair = iolist_to_binary(binary_holders(0, [PidA, PidB], 2, Opts)),
        IdField = iolist_to_binary(io_lib:format("\"id\":\"~B\"", [Id])),
        ?assertEqual(2, length(binary:matches(Pair, IdField))),
        Bounded = iolist_to_binary(binary_holders(0, [PidA, PidB], 2,
            Opts#{max_refc_binary_entries_per_tick => 1})),
        ?assertEqual(1, length(binary:matches(Bounded, IdField))),
        ?assertMatch({_, _}, binary:match(Bounded, <<"\"skipped_processes\":1">>)),
        PidA ! {release, Parent},
        receive {released, PidA} -> ok after 1000 -> error(release_timeout) end,
        After = iolist_to_binary(binary_holders(0, [PidA, PidB], 2, Opts)),
        ?assertEqual(1, length(binary:matches(After, IdField))),
        PidB ! {release, Parent},
        receive {released, PidB} -> ok after 1000 -> error(release_timeout) end,
        ?assertEqual(nomatch, binary:match(
            iolist_to_binary(binary_holders(0, [PidA, PidB], 2, Opts)), IdField)),
        PidA ! {hold, Parent, {binary:copy(<<2>>, 2048), binary:copy(<<3>>, 4096)}},
        receive {held, PidA} -> ok after 1000 -> error(hold_timeout) end,
        Truncated = iolist_to_binary(binary_holders(0, [PidA], 1,
            Opts#{max_refc_binary_entries_per_process => 1})),
        ?assertEqual(1, length(binary:matches(Truncated, <<"\"id\":">>))),
        ?assertMatch({_, _}, binary:match(Truncated,
            <<"\"truncated_processes\":1,\"truncated_entries\":1">>))
    after
        PidA ! stop,
        PidB ! stop
    end.

share_test_binary(PidA, PidB, Parent) ->
    Bin = binary:copy(<<1>>, 4096),
    lists:foreach(fun(Pid) -> Pid ! {hold, Parent, Bin} end, [PidA, PidB]),
    lists:foreach(fun(Pid) ->
        receive {held, Pid} -> ok after 1000 -> error(hold_timeout) end
    end, [PidA, PidB]).

test_holder() ->
    receive
        {hold, From, Bin} -> From ! {held, self()}, test_hold(Bin);
        {release, From} ->
            true = erlang:garbage_collect(),
            From ! {released, self()},
            test_holder();
        stop -> ok
    end.

test_hold(Bin) ->
    receive
        Message = {release, _} when is_binary(Bin); is_tuple(Bin) ->
            self() ! Message,
            test_holder();
        stop -> ok
    end.

-endif.
