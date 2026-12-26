-module(beam_control_nif).

-export([
    load/0,
    load/1,
    normal_step/2,
    dirty_cpu/2,
    dirty_io_sleep/1,
    noop/1
]).

-on_load(init/0).

init() ->
    case os:getenv("BEAM_CONTROL_SKIP_NIF") of
        "1" ->
            ok;
        _ ->
            case load() of
                ok -> ok;
                {error, _Reason} -> ok
            end
    end.

load() ->
    load(default_path()).

load(Path) when is_list(Path) ->
    erlang:load_nif(Path, 0).

default_path() ->
    case code:priv_dir(beam_control) of
        {error, bad_name} ->
            filename:join(["priv", "beam_control_nif"]);
        PrivDir ->
            filename:join(PrivDir, "beam_control_nif")
    end.

normal_step(_Seed, _Rounds) ->
    erlang:nif_error(nif_not_loaded).

dirty_cpu(_Seed, _Rounds) ->
    erlang:nif_error(nif_not_loaded).

dirty_io_sleep(_Millis) ->
    erlang:nif_error(nif_not_loaded).

noop(_Seed) ->
    erlang:nif_error(nif_not_loaded).
