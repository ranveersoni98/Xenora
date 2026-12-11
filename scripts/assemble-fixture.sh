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
mode=${1:-}

fixtures='add bitwise-branch float-exact or shifts ashr
    mubuf-subdword-load mubuf-subdword-store
    x9-constant-vs x9-constant-ps x9-varying-vs x9-varying-ps x9-multivarying-vs x9-multivarying-ps x9-mrt-ps x9-depth-ps x9-transform-vs x9-cbv-ps x9-mvp-vs x9-sample-ps
    x9-instanced-vs x9-multi-sample-ps x9-sample-d-gather-resinfo-ps x9-instance-id-ps x9-invalid-sample-ps
    x9-cmpx-ps x9-shadow-ps x9-shadow-array-cube-ps x9-shadow-main-ps x9-shadow-depth-ps x9-shadow-sampled-vs x9-array-cube-ps
    x9-mrt4-depth-ps x9-mrt4-long-cbv-ps x9-mrt-cbv-vs x9-mrt-sample-ps
    x9-half-vs x9-half-ps x9-int-ps x9-packed-ps x9-frexp-ps x9-f16-alu-ps x9-packed-sel-ps x9-vop3-f16-ps x9-vop3-fma-ps x9-vop3-ldexp-ps x9-vop3-min3-ps x9-vop3-med3-ps x9-vop3-pack-ps x9-vop3-max-ps x9-vop3-unary-ps x9-vop3-cvt-ps x9-vop3-round-ps x9-vop3-flr-rpi-ps
    scalar-alu vector-compare scalar-logic scalar-compare scalar-unary scalar-saveexec
    scalar-arith
    scalar-immediate vector-integer vector-compare-ft vector-vcc vop3-carry vop3-integer
    vop3-compare vop3-compare64 vop3-compare-const vector-unary vector-compare-64 vector-compare-16 scalar-memory runtime-branch sopp-execnz
    vector-round vector-compare-f32 vop3-compare-f32
    vector-f32 vop3-float-975 vop3p-integer vop3p-dot vop3p-f16 vop3p-select llvm-xcheck
    vector-f32 vop3-float-975 llvm-xcheck
    sopc-bit-tests-b32 sopc-bit-tests-b64 sopc-wide-compare
<<<<<<< HEAD
<<<<<<< HEAD
<<<<<<< HEAD
    vector-f32 vop3-float-975 vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
    vector-f32 vop3-float-975 vop3-float-arithmetic vop3-unary-conversion vop3-half-conversion vop1-floor-rpi vop3-unary-integer vop3-unary-rounding vop3-int-ternary vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
=======
    vector-f32 vop3-float-975 vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-half-rounding-cover vop1-f32-fract-frexp vop1-operand-sources vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
    vector-f32 vop3-float-975 vop3-float-arithmetic vop3-unary-conversion vop3-half-conversion vop1-floor-rpi vop1-floor-rpi-cover vop3-unary-integer vop3-unary-rounding vop3-int-ternary vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-half-rounding-cover vop1-f32-fract-frexp vop1-operand-sources vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
>>>>>>> 313c303c3 (vop1: resolve seven operand variants and cite rejected encodings)
=======
    vector-f32 vop3-float-975 vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-half-rounding-cover vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
    vector-f32 vop3-float-975 vop3-float-arithmetic vop3-unary-conversion vop3-half-conversion vop1-floor-rpi vop1-floor-rpi-cover vop3-unary-integer vop3-unary-rounding vop3-int-ternary vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-half-rounding-cover vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop3-f16 llvm-xcheck
>>>>>>> 21a549aa3 (acceptance: verify 29 VOP1 forms on CPU and Metal)
=======
    vector-f32 vop3-float-975 vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop2-legacy-mul vop3-f16 llvm-xcheck
    vector-f32 vop3-float-975 vop3-float-arithmetic vop3-unary-conversion vop3-half-conversion vop1-floor-rpi vop3-unary-integer vop3-unary-rounding vop3-int-ternary vop3p-integer vop3p-dot vop3p-f16 vop3p-select vop1-f16-conversions vop1-int-conversions vop1-half-rounding vop1-f32-fract-frexp vop2-f16 vop2-pkrtz vop2-legacy-mul vop3-f16 llvm-xcheck
>>>>>>> 388bdeeae (acceptance: verify 29 VOP2 forms on CPU and Metal)
    data-share data-share-atomic data-share-pair
    ds-read-i8-copy ds-read-u8-copy ds-read-i16-copy ds-read-u16-copy ds-read-i16-odd-base ds-read-u8-base
    ds-write-b8-packed ds-write-b16-packed
    ds-and-b32-reduction ds-or-b32-reduction ds-xor-b32-reduction
    ds-and-rtn-b32-copy ds-or-rtn-b32-copy ds-xor-rtn-b32-copy
    ds-min-i32-reduction ds-max-i32-reduction ds-min-u32-reduction ds-max-u32-reduction
    ds-min-rtn-i32-copy ds-max-rtn-i32-copy ds-min-rtn-u32-copy ds-max-rtn-u32-copy
    ds-rsub-u32-reduction ds-sub-u32-reduction ds-inc-u32-reduction ds-dec-u32-reduction
    ds-dec-rtn-u32-copy ds-sub-rtn-u32-copy ds-inc-rtn-u32-copy ds-rsub-rtn-u32-copy
    ds-mskor-b32-reduction ds-cmpst-b32-reduction
    ds-cmpst-rtn-b32-copy ds-mskor-rtn-b32-copy ds-wrxchg-rtn-b32-copy
    ds-cmpst-f32-copy ds-cmpst-rtn-f32-alias
    ds-add-f32-copy ds-add-rtn-f32-alias ds-add-f32-reduction
    ds-read2st64-b32-copy ds-read2st64-b32-alias ds-write2st64-b32-copy ds-write2st64-b32-alias
    ds-wrxchg2-rtn-b32-copy ds-wrxchg2st64-rtn-b32-copy
    ds-wide-b64-copy ds-wide-b96-copy ds-wide-b128-copy
    ds-read-addtid-b32-copy ds-write-addtid-b32-copy
    ds-permute-masked ds-bpermute-masked
    ds-swizzle-bitmask ds-swizzle-quad ds-swizzle-fft ds-swizzle-rotate
    ds-read-u8-d16-copy ds-read-u8-d16-hi-copy
    ds-read-i8-d16-copy ds-read-i8-d16-hi-copy
    ds-read-u16-d16-copy ds-read-u16-d16-hi-copy ds-read-u16-d16-hi-alias
    ds-write-b8-d16-hi-copy ds-write-b16-d16-hi-copy
    ds-read2-b64-copy ds-read2st64-b64-copy ds-write2-b64-copy ds-write2st64-b64-copy

    image-sample-lz-dmask1 image-sample-lz-dmask8 image-sample-lz-dmask5
    image-sample-lz-dmaskf image-sample-l-lod0 image-sample-l-lod1 image-sample-b image-sample-d image-gather4
    image-load image-load-mip image-store image-store-mip image-store-dmask5 image-get-resinfo
    vector-convert vop3-mul32 vop3-half-unary-coverage rgb565-rgba8
    mubuf-atomic mubuf-load-x2 mubuf-load-x4 mubuf-store-x2 mubuf-store-x4 mtbuf32-copy-x mtbuf32-copy-xy mtbuf32-copy-xyzw
    mtbuf-unorm-16x2-load mtbuf-unorm-16x2-store mtbuf-snorm-16x2-load mtbuf-snorm-16x2-store
    mtbuf-unorm-8x4-load mtbuf-unorm-8x4-store mtbuf-snorm-8x4-load mtbuf-snorm-8x4-store
    mtbuf-unorm-16x4-load mtbuf-unorm-16x4-store mtbuf-snorm-16x4-load mtbuf-snorm-16x4-store
    mtbuf-unorm-16x2-indexed-load mtbuf-snorm-16x2-indexed-load
    mtbuf-unorm-8x4-indexed-load mtbuf-snorm-8x4-indexed-load
    mtbuf-unorm-16x4-indexed-load mtbuf-snorm-16x4-indexed-load
    mtbuf32-indexed-load-xy mtbuf32-indexed-load-xyzw mtbuf32-bound-store-xy mtbuf32-bound-store-xyzw
    mtbuf32-wide-store-xy mtbuf32-wide-store-xyzw
    flat-copy-x4 flat-global-forms scratch-private scratch-private-x3 scratch-private-subword scratch-private-imm'

prep_fixtures='prep-vop3p-dot prep-vopc-cmpx prep-fma prep-mimg-image-load prep-mimg-image-load-mip prep-ds-exchange
    prep-mubuf-multiword prep-sopp-loop-zero prep-sopp-loop-one prep-sopp-loop-multi
    prep-sopp-loop-unproven prep-dpp-lanes'

assemble_set() {
    directory=$1
    shift
    for name in "$@"; do
        "$llvm_bin/llvm-mc" -triple=amdgcn-amd-amdhsa -mcpu=gfx1030 -mattr=+wavefrontsize32 \
            -filetype=obj "$directory/$name.s" -o "$scratch/$name.o"
        "$llvm_bin/llvm-objcopy" -O binary --only-section=.text "$scratch/$name.o" "$scratch/$name.bin"
    done
}

check_set() {
    directory=$1
    shift
    # A tool failure leaves every checked-in fixture at its original bytes.
    for name in "$@"; do
        if [ "$mode" = --check ]; then
            cmp "$scratch/$name.bin" "$directory/$name.bin"
        else
            cp "$scratch/$name.bin" "$directory/$name.bin"
        fi
    done
}

# The word splitting here is intentional: both variables are controlled lists.
# shellcheck disable=SC2086
assemble_set fixtures/rdna2 $fixtures
# shellcheck disable=SC2086
assemble_set fixtures/rdna2-preparation $prep_fixtures
# shellcheck disable=SC2086
check_set fixtures/rdna2 $fixtures
# shellcheck disable=SC2086
check_set fixtures/rdna2-preparation $prep_fixtures
