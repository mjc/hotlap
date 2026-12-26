#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 5 ]]; then
    echo "usage: $0 OUTPUT_PREFIX BINDIR ROOTDIR PROGNAME BEAM_ARG..." >&2
    exit 2
fi

output_prefix=$1
bindir=$2
rootdir=$3
progname=$4
shift 4
beam="$bindir/beam.smp"

if [[ ! -x $beam ]]; then
    echo "OTP emulator is not executable: $beam" >&2
    exit 2
fi

exec heaptrack --record-only -o "$output_prefix" \
    env BINDIR="$bindir" ROOTDIR="$rootdir" PROGNAME="$progname" EMU=beam \
    "$beam" "$@"
