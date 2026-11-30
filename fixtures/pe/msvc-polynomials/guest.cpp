// SPDX-License-Identifier: GPL-3.0-or-later

// Original Win64 guest for the floating-point return and mixed argument
// registers of ten MSVCP140_2 polynomial exports.

using u32 = unsigned int;
using u64 = unsigned long long;

extern "C" int _fltused = 0;

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) double __std_smf_hermite(u32, double) noexcept;
__declspec(dllimport) float __std_smf_hermitef(u32, float) noexcept;
__declspec(dllimport) double __std_smf_laguerre(u32, double) noexcept;
__declspec(dllimport) float __std_smf_laguerref(u32, float) noexcept;
__declspec(dllimport) double __std_smf_assoc_laguerre(u32, u32, double) noexcept;
__declspec(dllimport) float __std_smf_assoc_laguerref(u32, u32, float) noexcept;
__declspec(dllimport) double __std_smf_legendre(u32, double) noexcept;
__declspec(dllimport) float __std_smf_legendref(u32, float) noexcept;
__declspec(dllimport) double __std_smf_assoc_legendre(u32, u32, double) noexcept;
__declspec(dllimport) float __std_smf_assoc_legendref(u32, u32, float) noexcept;
}

#define CHECK(condition) do { if (!(condition)) return __LINE__; } while (0)

static u32 verify_polynomials() {
#ifdef REFUSE_DEGREE
    (void)__std_smf_hermite(65, 0.5);
    // Reaching here means the service accepted an out-of-scope degree.
    return 1;
#elif defined(REFUSE_ORDER)
    (void)__std_smf_assoc_laguerre(1, 65, 0.5);
    return 2;
#elif defined(REFUSE_DOMAIN)
    (void)__std_smf_legendref(2, 1.25f);
    return 3;
#elif defined(REFUSE_INFINITY)
    const double infinity = __builtin_bit_cast(double, 0x7ff0000000000000ULL);
    (void)__std_smf_laguerre(1, infinity);
    return 4;
#else
    // H1(x) = 2x and H3(x) = 8x^3 - 12x.
    CHECK(__std_smf_hermite(1, -1.5) == -3.0);
    CHECK(__std_smf_hermitef(1, -1.5f) == -3.0f);
    CHECK(__std_smf_hermite(3, 0.5) == -5.0);
    CHECK(__std_smf_hermitef(3, 0.5f) == -5.0f);

    // L2(x) = 1 - 2x + x^2/2 and L_n(0) = 1.
    CHECK(__std_smf_laguerre(2, 1.0) == -0.5);
    CHECK(__std_smf_laguerref(2, 1.0f) == -0.5f);
    CHECK(__std_smf_laguerre(64, 0.0) == 1.0);
    CHECK(__std_smf_laguerref(64, 0.0f) == 1.0f);

    // L1^3(x) = 4 - x and L2^1(x) = 3 - 3x + x^2/2.
    CHECK(__std_smf_assoc_laguerre(1, 3, 2.0) == 2.0);
    CHECK(__std_smf_assoc_laguerref(1, 3, 2.0f) == 2.0f);
    CHECK(__std_smf_assoc_laguerre(2, 1, 1.0) == 0.5);
    CHECK(__std_smf_assoc_laguerref(2, 1, 1.0f) == 0.5f);
    CHECK(__std_smf_assoc_laguerre(1, 64, 0.0) == 65.0);
    CHECK(__std_smf_assoc_laguerref(1, 64, 0.0f) == 65.0f);

    // P2(x) = (3x^2 - 1)/2 and P3(x) = (5x^3 - 3x)/2.
    CHECK(__std_smf_legendre(2, 0.5) == -0.125);
    CHECK(__std_smf_legendref(2, 0.5f) == -0.125f);
    CHECK(__std_smf_legendre(3, -0.5) == 0.4375);
    CHECK(__std_smf_legendref(3, -0.5f) == 0.4375f);

    // Without the Condon–Shortley phase, P1^1(0) = 1,
    // P3^1(0) = -3/2 and P2^2(0) = 3 by differentiation.
    CHECK(__std_smf_assoc_legendre(1, 1, 0.0) == 1.0);
    CHECK(__std_smf_assoc_legendref(1, 1, 0.0f) == 1.0f);
    CHECK(__std_smf_assoc_legendre(3, 1, 0.0) == -1.5);
    CHECK(__std_smf_assoc_legendref(3, 1, 0.0f) == -1.5f);
    CHECK(__std_smf_assoc_legendre(2, 2, 0.0) == 3.0);
    CHECK(__std_smf_assoc_legendref(2, 2, 0.0f) == 3.0f);
    // P1^1(3/4) is sqrt(7)/4 in this convention. Orders above the degree vanish.
    const double phase_free = __std_smf_assoc_legendre(1, 1, 0.75);
    const float phase_freef = __std_smf_assoc_legendref(1, 1, 0.75f);
    CHECK(phase_free > 0.66143 && phase_free < 0.66145);
    CHECK(phase_freef > 0.66143f && phase_freef < 0.66145f);
    CHECK(__builtin_bit_cast(u64, __std_smf_assoc_legendre(1, 2, 0.5)) == 0);
    CHECK(__builtin_bit_cast(u32, __std_smf_assoc_legendref(1, 2, 0.5f)) == 0);
    // The odd-order wrapper negates the positive zero for m > n.
    CHECK(__builtin_bit_cast(u64, __std_smf_assoc_legendre(0, 1, 0.5)) == 0x8000000000000000ULL);
    CHECK(__builtin_bit_cast(u32, __std_smf_assoc_legendref(0, 1, 0.5f)) == 0x80000000U);

    // The polynomial wrappers preserve a quiet NaN, including sign and payload.
    const double nan = __builtin_bit_cast(double, 0xfff8000000001234ULL);
    const float nanf = __builtin_bit_cast(float, 0x7fc01234U);
    const u64 quiet = 0xfff8000000001234ULL;
    const u32 quietf = 0x7fc01234U;
    CHECK(__builtin_bit_cast(u64, __std_smf_hermite(3, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_hermitef(3, nanf)) == quietf);
    CHECK(__builtin_bit_cast(u64, __std_smf_laguerre(3, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_laguerref(3, nanf)) == quietf);
    CHECK(__builtin_bit_cast(u64, __std_smf_assoc_laguerre(3, 1, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_assoc_laguerref(3, 1, nanf)) == quietf);
    CHECK(__builtin_bit_cast(u64, __std_smf_legendre(3, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_legendref(3, nanf)) == quietf);
    CHECK(__builtin_bit_cast(u64, __std_smf_assoc_legendre(3, 1, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_assoc_legendref(3, 1, nanf)) == quietf);
    CHECK(__builtin_bit_cast(u64, __std_smf_assoc_legendre(65, 65, nan)) == quiet);
    CHECK(__builtin_bit_cast(u32, __std_smf_assoc_legendref(65, 65, nanf)) == quietf);
    return 0;
#endif
}

#ifdef POLYNOMIALS_DLL
extern "C" {
__declspec(dllexport) u32 PolynomialResult = 5;
__declspec(dllexport) volatile u32 *PolynomialDetachCount = nullptr;
}

extern "C" int module_entry(void *, u32 reason, void *) {
    if (reason == 1) {
        // DLL_PROCESS_ATTACH must see the already-bound MSVCP imports.
        PolynomialResult = verify_polynomials();
    } else if (reason == 0 && PolynomialDetachCount != nullptr) {
        // Keep the detach witness in storage owned by the executable.
        *PolynomialDetachCount = *PolynomialDetachCount + 1;
    }
    return 1;
}
#else
extern "C" void entry() {
    ExitProcess(verify_polynomials());
}
#endif
