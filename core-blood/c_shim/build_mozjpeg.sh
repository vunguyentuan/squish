#!/bin/bash
set -euo pipefail

SHIM_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SHIM_DIR/../.." && pwd)"
VENDOR="$REPO_ROOT/core/vendor/mozjpeg-sys/vendor"
OUT="$SHIM_DIR/build"
INC="$OUT/include"
OBJ="$OUT/obj"
mkdir -p "$INC" "$OBJ"

cat > "$INC/jversion.h" <<'EOF'
#define JVERSION "2.2.3"
#define JCOPYRIGHT "Copyright (C) The libjpeg-turbo Project, Mozilla, and many others"
#define JCOPYRIGHT_SHORT JCOPYRIGHT
EOF

cat > "$INC/jconfigint.h" <<'EOF'
#define BUILD "blood-squish-mozjpeg"
#ifndef INLINE
#define INLINE inline __attribute__((always_inline))
#endif
#ifndef HIDDEN
#define HIDDEN __attribute__((visibility("hidden")))
#endif
#ifndef THREAD_LOCAL
#define HAVE_THREAD_LOCAL
#define THREAD_LOCAL __thread
#endif
#define SIZEOF_SIZE_T 8
#ifndef HAVE_BUILTIN_CTZL
#define HAVE_BUILTIN_CTZL 1
#endif
#define FALLTHROUGH
#define PACKAGE_NAME "mozjpeg-squish"
#define VERSION "2.2.3"
EOF

cat > "$INC/jconfig.h" <<'EOF'
#define JPEG_LIB_VERSION 62
#define LIBJPEG_TURBO_VERSION 0
#define BITS_IN_JSAMPLE 8
#define STDC_HEADERS 1
#define NO_GETENV 1
#define NO_PUTENV 1
#define HAVE_STDLIB_H 1
#define HAVE_UNSIGNED_CHAR 1
#define HAVE_UNSIGNED_SHORT 1
#define MEM_SRCDST_SUPPORTED 1
#define WITH_SIMD 1
EOF

cat > "$INC/neon-compat.h" <<'EOF'
#define BUILTIN_CLZ(x)  __builtin_clz(x)
#define BUILTIN_CLZLL(x)  __builtin_clzll(x)
#define BUILTIN_BSWAP32(x)  __builtin_bswap32(x)
#define BUILTIN_BSWAP64(x)  __builtin_bswap64(x)
EOF

CFLAGS=(-O3 -fPIC -w -DNO_PROC_FOPEN=1 -I"$INC" -I"$VENDOR" -I"$VENDOR/simd" -I"$VENDOR/simd/arm")

SOURCES=(
    jcapimin.c jcapistd.c jccoefct.c jccolor.c
    jcdctmgr.c jcext.c jchuff.c jcinit.c
    jcmainct.c jcmarker.c jcmaster.c jcomapi.c
    jcparam.c jcphuff.c jcprepct.c jcsample.c
    jctrans.c jdapimin.c jdapistd.c jdatadst.c
    jdatasrc.c jdcoefct.c jdcolor.c jddctmgr.c
    jdhuff.c jdinput.c jdmainct.c jdmarker.c
    jdmaster.c jdmerge.c jdphuff.c jdpostct.c
    jdsample.c jdtrans.c jerror.c jfdctflt.c
    jfdctfst.c jfdctint.c jidctflt.c jidctfst.c
    jidctint.c jidctred.c jmemmgr.c jmemnobs.c
    jquant1.c jquant2.c jutils.c
    simd/arm/jcgray-neon.c
    simd/arm/jcphuff-neon.c
    simd/arm/jcsample-neon.c
    simd/arm/jdmerge-neon.c
    simd/arm/jdsample-neon.c
    simd/arm/jfdctfst-neon.c
    simd/arm/jidctred-neon.c
    simd/arm/jquanti-neon.c
    simd/arm/jidctfst-neon.c
    simd/arm/aarch64/jsimd.c
)

OBJS=()
pids=()
for src in "${SOURCES[@]}"; do
    base="${src//\//_}"
    obj="$OBJ/${base%.c}.o"
    OBJS+=("$obj")
    clang "${CFLAGS[@]}" -c "$VENDOR/$src" -o "$obj" &
    pids+=($!)
done
asm_obj="$OBJ/simd_arm_aarch64_jsimd_neon.o"
OBJS+=("$asm_obj")
clang "${CFLAGS[@]}" -xassembler-with-cpp -c "$VENDOR/simd/arm/aarch64/jsimd_neon.S" -o "$asm_obj" &
pids+=($!)

fail=0
for pid in "${pids[@]}"; do
    wait "$pid" || fail=1
done
[ "$fail" -eq 0 ] || exit 1

rm -f "$OUT/libmozjpeg_squish.a"
ar rcs "$OUT/libmozjpeg_squish.a" "${OBJS[@]}"
echo "Built $OUT/libmozjpeg_squish.a ($(du -h "$OUT/libmozjpeg_squish.a" | cut -f1))"
