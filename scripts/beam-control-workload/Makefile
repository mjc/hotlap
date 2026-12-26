CC ?= cc
UNAME_S := $(shell uname -s)
ERL ?= erl
ERLC ?= erlc

ERTS_INCLUDE_DIR := $(shell $(ERL) -noshell -eval 'io:format("~s", [filename:join([code:root_dir(), "erts-" ++ erlang:system_info(version), "include"])]), halt().')
NIF_SRC := c_src/beam_control_nif.c
NIF_OUT := priv/beam_control_nif.so

CFLAGS ?= -O2 -g -Wall -Wextra -Werror -fPIC -I"$(ERTS_INCLUDE_DIR)"

ifeq ($(UNAME_S),Darwin)
  LDFLAGS ?= -dynamiclib -undefined dynamic_lookup
else
  LDFLAGS ?= -shared
endif

.PHONY: all nif erl clean

all: nif erl

nif: $(NIF_OUT)

$(NIF_OUT): $(NIF_SRC)
	@mkdir -p priv
	$(CC) $(CFLAGS) $(NIF_SRC) $(LDFLAGS) -o $(NIF_OUT)

erl: ebin/beam_control_nif.beam ebin/bench.beam

ebin/%.beam: src/%.erl
	@mkdir -p ebin
	$(ERLC) +debug_info -o ebin $<

clean:
	rm -rf priv ebin _build
