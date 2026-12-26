-module(hotlap_beam_tests).
-include_lib("eunit/include/eunit.hrl").
-include_lib("kernel/include/file.hrl").

sidecar_header_memory_and_footer_test() ->
    Path = filename:join(
        os:getenv("TMPDIR", "/tmp"),
        "hotlap-beam-eunit-" ++ integer_to_list(erlang:system_time(nanosecond))
    ),
    try
        {ok, Handle} = hotlap_beam:start(Path, #{enable_msacc => false, max_samples => 1, interval_ms => 10000}),
        ok = hotlap_beam:snapshot(Handle),
        {ok, _Summary} = hotlap_beam:stop(Handle),
        {ok, Bytes} = file:read_file(Path),
        Text = binary_to_list(Bytes),
        ?assert(string:find(Text, "\"kind\":\"header\"") =/= nomatch),
        ?assert(string:find(Text, "\"platform\":") =/= nomatch),
        ?assert(string:find(Text, "\"word_size_bytes\":") =/= nomatch),
        ?assert(string:find(Text, "\"system_time_ns\":") =/= nomatch),
        ?assert(string:find(Text, "\"kind\":\"memory_snapshot\"") =/= nomatch),
        ?assert(string:find(Text, "\"carrier_bytes\":") =/= nomatch),
        ?assert(string:find(Text, "\"block_bytes\":") =/= nomatch),
        ?assert(string:find(Text, "\"carrier_bytes\":0") =:= nomatch),
        ?assert(string:find(Text, "\"kind\":\"footer\"") =/= nomatch),
        ?assertEqual(nomatch, binary:match(Bytes, <<"refc_binary_holders">>)),
        ?assert(string:find(Text, "\"exec_incarnation\":") =/= nomatch),
        ?assert(string:find(Text, "\"os_pid\":") =/= nomatch),
        {ok, Info} = file:read_file_info(Path),
        ?assertEqual(8#600, Info#file_info.mode band 8#777)
    after
        _ = file:delete(Path)
    end.

parent_death_finalizes_sidecar_test() ->
    Path = filename:join(
        os:getenv("TMPDIR", "/tmp"),
        "hotlap-beam-parent-" ++ integer_to_list(erlang:system_time(nanosecond))
    ),
    Parent = self(),
    Caller = spawn(fun() ->
        {ok, #{collector := Collector}} =
            hotlap_beam:start(Path, #{enable_msacc => false, duration_ms => 30000}),
        Parent ! {started, Collector},
        receive exit_now -> ok end
    end),
    receive {started, Collector} ->
        Monitor = erlang:monitor(process, Collector),
        Caller ! exit_now,
        receive {'DOWN', Monitor, process, Collector, normal} -> ok
        after 1000 -> error(parent_death_timeout) end
    after 1000 -> error(start_timeout) end,
    try
        {ok, Bytes} = file:read_file(Path),
        ?assert(string:find(binary_to_list(Bytes), "\"kind\":\"footer\"") =/= nomatch)
    after
        _ = file:delete(Path)
    end.

preexisting_msacc_is_preserved_test() ->
    false = msacc:start(),
    Path = filename:join(
        os:getenv("TMPDIR", "/tmp"),
        "hotlap-beam-msacc-" ++ integer_to_list(erlang:system_time(nanosecond))
    ),
    try
        timer:sleep(20),
        Before = msacc_totals(),
        ?assert(lists:any(fun(Total) -> Total > 0 end, maps:values(Before))),
        {ok, Handle} = hotlap_beam:start(Path, #{enable_msacc => true, max_samples => 1, interval_ms => 10000}),
        After = msacc_totals(),
        maps:foreach(fun(Key, Total) ->
            ?assert(maps:get(Key, After) >= Total)
        end, Before),
        _ = hotlap_beam:snapshot(Handle),
        {ok, _} = hotlap_beam:stop(Handle),
        ?assert(is_list(msacc:stats())),
        ?assertMatch({error, eexist}, hotlap_beam:start(Path, #{enable_msacc => true})),
        ?assert(is_list(msacc:stats()))
    after
        msacc:stop(),
        _ = file:delete(Path)
    end.

msacc_totals() ->
    maps:from_list([{{Type, Id}, lists:sum(maps:values(Counters))}
        || #{type := Type, id := Id, counters := Counters} <-
            erlang:statistics(microstate_accounting)]).

wait_for_footer(_Path, 0) -> false;
wait_for_footer(Path, Attempts) ->
    case file:read_file(Path) of
        {ok, Bytes} ->
            case binary:match(Bytes, <<"\"kind\":\"footer\"">>) of
                nomatch -> timer:sleep(10), wait_for_footer(Path, Attempts - 1);
                _ -> true
            end;
        _ -> timer:sleep(10), wait_for_footer(Path, Attempts - 1)
    end.

budget_and_open_failure_restore_observer_state_test() ->
    ?assertNot(maps:get(enable_msacc, hotlap_beam:default_opts())),
    Path = filename:join(os:getenv("TMPDIR", "/tmp"), "beam-budget-" ++ integer_to_list(erlang:system_time(nanosecond))),
    try
        ?assertMatch({error, _}, hotlap_beam:start(Path, #{max_bytes => 10, enable_msacc => true})),
        ?assertMatch({error, eexist}, hotlap_beam:start(Path, #{enable_msacc => true})),
        ?assertNot(msacc:stop()),
        {ok, Bytes} = file:read_file(Path),
        ?assertEqual(0, byte_size(Bytes))
    after file:delete(Path) end.

deadline_and_repeated_stop_test() ->
    Path = filename:join(os:getenv("TMPDIR", "/tmp"), "beam-deadline-" ++ integer_to_list(erlang:system_time(nanosecond))),
    try
        {ok, Handle} = hotlap_beam:start(Path, #{duration_ms => 10, interval_ms => 1000, enable_msacc => true}),
        ?assert(wait_for_footer(Path, 100)),
        ?assertMatch({ok, #{samples := 0}}, hotlap_beam:stop(Handle)),
        ?assertEqual({error, closed}, hotlap_beam:stop(Handle)),
        ?assertEqual({error, closed}, hotlap_beam:snapshot(Handle)),
        ?assertNot(msacc:stop())
    after file:delete(Path) end.

sample_cap_finalizes_without_stop_test() ->
    Path = filename:join(os:getenv("TMPDIR", "/tmp"),
        "beam-cap-" ++ integer_to_list(erlang:system_time(nanosecond))),
    try
        {ok, #{collector := Collector} = Handle} = hotlap_beam:start(Path,
            #{max_samples => 2, interval_ms => 5, enable_refc_binary_holders => true,
              max_refc_binary_entries_per_tick => 0}),
        Monitor = erlang:monitor(process, Collector),
        receive {'DOWN', Monitor, process, Collector, _} -> ok after 1000 -> error(cap_timeout) end,
        {ok, Bytes} = file:read_file(Path),
        ?assertMatch({_, _}, binary:match(Bytes, <<"\"samples_emitted\":2">>)),
        Rows = [json:decode(Line) || Line <- binary:split(Bytes, <<"\n">>, [global, trim_all])],
        Holders = [H || #{<<"refc_binary_holders">> := H} <- Rows],
        ?assertEqual(2, length(Holders)),
        lists:foreach(fun(H) ->
            ?assertMatch(#{<<"entries">> := [], <<"truncated_entries">> := 0}, H),
            ?assert(maps:get(<<"skipped_processes">>, H) > 0)
        end, Holders),
        ?assertMatch({ok, #{samples := 2}}, hotlap_beam:stop(Handle)),
        ?assertEqual({error, closed}, hotlap_beam:stop(Handle))
    after file:delete(Path) end.
