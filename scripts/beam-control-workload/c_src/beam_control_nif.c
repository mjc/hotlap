#include <erl_nif.h>
#include <errno.h>
#include <stdint.h>
#include <time.h>

#if defined(_WIN32)
#error "POSIX nanosleep required for beam_control_nif"
#endif

static uint64_t xorshift64_step(uint64_t x) {
    if (x == 0) {
        x = 0x9e3779b97f4a7c15ULL;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return x;
}

static uint64_t run_mix_loop(uint64_t seed, uint64_t rounds) {
    uint64_t state = seed;
    for (uint64_t i = 0; i < rounds; i++) {
        state = xorshift64_step(state ^ (i * 0x9e3779b97f4a7c15ULL));
    }
    return state;
}

static ERL_NIF_TERM beam_control_nif_normal_step(
    ErlNifEnv *env,
    int argc,
    const ERL_NIF_TERM argv[]
) {
    ErlNifUInt64 seed = 0;
    ErlNifUInt64 rounds = 0;
    if (argc != 2 || !enif_get_uint64(env, argv[0], &seed) ||
        !enif_get_uint64(env, argv[1], &rounds)) {
        return enif_make_badarg(env);
    }
    /* Cap normal NIF work so callers stay scheduler-friendly. */
    if (rounds > 200000ULL) {
        return enif_make_badarg(env);
    }
    uint64_t out = run_mix_loop((uint64_t)seed, (uint64_t)rounds);
    return enif_make_uint64(env, (ErlNifUInt64)out);
}

static ERL_NIF_TERM beam_control_nif_dirty_cpu(
    ErlNifEnv *env,
    int argc,
    const ERL_NIF_TERM argv[]
) {
    ErlNifUInt64 seed = 0;
    ErlNifUInt64 rounds = 0;
    if (argc != 2 || !enif_get_uint64(env, argv[0], &seed) ||
        !enif_get_uint64(env, argv[1], &rounds)) {
        return enif_make_badarg(env);
    }
    uint64_t out = run_mix_loop((uint64_t)seed, (uint64_t)rounds);
    return enif_make_uint64(env, (ErlNifUInt64)out);
}

static ERL_NIF_TERM beam_control_nif_dirty_io_sleep(
    ErlNifEnv *env,
    int argc,
    const ERL_NIF_TERM argv[]
) {
    ErlNifUInt64 millis = 0;
    if (argc != 1 || !enif_get_uint64(env, argv[0], &millis)) {
        return enif_make_badarg(env);
    }
    if (millis > 5000ULL) {
        return enif_make_badarg(env);
    }
    struct timespec req;
    req.tv_sec = (time_t)(millis / 1000ULL);
    req.tv_nsec = (long)((millis % 1000ULL) * 1000000ULL);
    struct timespec rem = {0, 0};
    int rc = 0;
    while ((rc = nanosleep(&req, &rem)) == -1 && errno == EINTR) {
        req = rem;
    }
    if (rc == -1) {
        return enif_raise_exception(
            env,
            enif_make_tuple2(
                env,
                enif_make_atom(env, "nanosleep_failed"),
                enif_make_int(env, errno)
            )
        );
    }
    return enif_make_uint64(env, millis);
}

static ERL_NIF_TERM beam_control_nif_noop(
    ErlNifEnv *env,
    int argc,
    const ERL_NIF_TERM argv[]
) {
    ErlNifUInt64 seed = 0;
    if (argc != 1 || !enif_get_uint64(env, argv[0], &seed)) {
        return enif_make_badarg(env);
    }
    return enif_make_uint64(env, seed);
}

static ErlNifFunc nif_funcs[] = {
    {"normal_step", 2, beam_control_nif_normal_step, 0},
    {"dirty_cpu", 2, beam_control_nif_dirty_cpu, ERL_NIF_DIRTY_JOB_CPU_BOUND},
    {"dirty_io_sleep", 1, beam_control_nif_dirty_io_sleep, ERL_NIF_DIRTY_JOB_IO_BOUND},
    {"noop", 1, beam_control_nif_noop, 0}
};

ERL_NIF_INIT(beam_control_nif, nif_funcs, NULL, NULL, NULL, NULL)
