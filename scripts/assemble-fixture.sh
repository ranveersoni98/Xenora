#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

cd "$(dirname "$0")/.."
llvm_bin=${LLVM_BIN:-$(brew --prefix llvm)/bin}
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
case "${1:-}" in
  --check|"") ;;
  *) printf '%s\n' 'usage: scripts/assemble-fixture.sh [--check]' >&2; exit 2 ;;
esac

fixtures='add bitwise-branch float-exact or shifts ashr
    mubuf-subdword-load mubuf-subdword-store
    x9-constant-vs x9-constant-ps x9-varying-vs x9-varying-ps x9-transform-vs
    x9-half-vs x9-half-ps x9-int-ps x9-packed-ps x9-frexp-ps x9-f16-alu-ps x9-packed-sel-ps x9-vop3-f16-ps x9-vop3-fma-ps x9-vop3-ldexp-ps x9-vop3-min3-ps x9-vop3-med3-ps x9-vop3-pack-ps x9-vop3-max-ps
    scalar-alu vector-compare scalar-logic scalar-compare scalar-unary scalar-saveexec
    scalar-arith
    scalar-immediate vector-integer vector-compare-ft vector-vcc vop3-carry vop3-integer
    vop3-compare vop3-compare64 vop3-compare-const vector-unary vector-compare-64 vector-compare-16 scalar-memory runtime-branch
    vector-round vector-compare-f32 vop3-compare-f32
    vector-f32 vop3-float-975 vop3-float-arithmetic vop3-unary-conversion vop3-unary-integer vop3-unary-rounding vop3-int-ternary vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
    image-sample-lz-dmask1 image-sample-lz-dmask8 image-sample-lz-dmask5
    image-sample-lz-dmaskf image-sample-l-lod0 image-sample-l-lod1
    vector-convert'

for name in $fixtures; do
    "$llvm_bin/llvm-mc" -triple=amdgcn-amd-amdhsa -mcpu=gfx1030 -mattr=+wavefrontsize32 \
        -filetype=obj "fixtures/rdna2/$name.s" -o "$scratch/$name.o"
    "$llvm_bin/llvm-objcopy" -O binary --only-section=.text "$scratch/$name.o" "$scratch/$name.bin"
done

# A tool failure leaves every checked-in fixture at its original bytes.
for name in $fixtures; do
    if [ "${1:-}" = --check ]; then
        cmp "$scratch/$name.bin" "fixtures/rdna2/$name.bin"
    else
        cp "$scratch/$name.bin" "fixtures/rdna2/$name.bin"
    fi
done
