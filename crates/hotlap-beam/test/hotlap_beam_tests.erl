-module(hotlap_beam_tests).
-include_lib("eunit/include/eunit.hrl").
-include_lib("kernel/include/file.hrl").

sidecar_header_memory_and_footer_test() ->
    Path = filename:join(
        os:getenv("TMPDIR", "/tmp"),
        "hotlap-beam-eunit-" ++ integer_to_list(erlang:system_time(nanosecond))
    ),
    try
        {ok, Handle} = hotlap_beam:start(Path, #{enable_msacc => false, max_samples => 1}),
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
    spawn(fun() ->
        {ok, _Handle} = hotlap_beam:start(Path, #{enable_msacc => false, duration_ms => 30000}),
        Parent ! started
    end),
    receive started -> ok after 5000 -> ?assert(false) end,
    try
        ?assert(wait_for_footer(Path, 100)),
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
        {ok, Handle} = hotlap_beam:start(Path, #{enable_msacc => true, max_samples => 1}),
        _ = hotlap_beam:snapshot(Handle),
        {ok, _} = hotlap_beam:stop(Handle),
        ?assert(is_list(msacc:stats())),
        true = msacc:stop()
    after
        _ = file:delete(Path)
    end.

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
