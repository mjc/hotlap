CC ?= cc
UNAME_S := $(shell uname -s)
ERL ?= erl
ERLC ?= erlc

ERTS_INCLUDE_DIR = $(shell $(ERL) -noshell -eval 'io:format("~s", [filename:join([code:root_dir(), "erts-" ++ erlang:system_info(version), "include"])]), halt().')
NIF_SRC := c_src/beam_control_nif.c
NIF_OUT := priv/beam_control_nif.so

# Keep ABI and warning flags even when callers supply optimization or other
# compiler/linker flags on the make command line.
BEAM_REQUIRED_CFLAGS := -Wall -Wextra -Werror -fPIC -I"$(ERTS_INCLUDE_DIR)"

ifeq ($(UNAME_S),Darwin)
  BEAM_REQUIRED_LDFLAGS := -dynamiclib -undefined dynamic_lookup
else
  BEAM_REQUIRED_LDFLAGS := -shared
endif

.PHONY: all nif erl clean

all: nif erl

nif: $(NIF_OUT)

$(NIF_OUT): $(NIF_SRC)
	@test -n "$(ERTS_INCLUDE_DIR)" || { echo "error: failed to resolve ERTS include directory via $(ERL)" >&2; exit 1; }
	@mkdir -p priv
	$(CC) $(CFLAGS) $(BEAM_REQUIRED_CFLAGS) $(NIF_SRC) $(LDFLAGS) $(BEAM_REQUIRED_LDFLAGS) -o $(NIF_OUT)

erl: ebin/beam_control_nif.beam ebin/bench.beam

ebin/%.beam: src/%.erl
	@mkdir -p ebin
	$(ERLC) +debug_info -o ebin $<

clean:
	rm -rf priv ebin _build
