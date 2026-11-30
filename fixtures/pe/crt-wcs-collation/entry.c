// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding guest for the documented C-locale wcscoll and
// wcsxfrm contracts. The positive guest exits nonzero at the first failed
// numbered check. Each control exits zero only for an adjacent wrong answer,
// so its expected nonzero status proves that the boundary was reached.

typedef unsigned short wchar_t;
typedef __SIZE_TYPE__ size_t;

_Static_assert(sizeof(wchar_t) == 2, "Microsoft x64 wchar_t width");

#define IMPORT __declspec(dllimport)
IMPORT int wcscmp(const wchar_t *, const wchar_t *);
IMPORT int wcscoll(const wchar_t *, const wchar_t *);
IMPORT size_t wcsxfrm(wchar_t *, const wchar_t *, size_t);
IMPORT __declspec(noreturn) void ExitProcess(unsigned int);

#if defined(XENORA_CONTROL_SIGN)

void entry(void) {
    const int relation = wcscoll(L"Beta", L"alpha");
    if (relation == 0)
        ExitProcess(0);
    if (relation < 0)
        ExitProcess(91);
    ExitProcess(92);
}

#elif defined(XENORA_CONTROL_GUARD)

void entry(void) {
    wchar_t transformed[] = {L'?', L'?', L'?', L'!', L'!'};
    if (wcsxfrm(transformed, L"Beta", 3) != 4)
        ExitProcess(70);
    if (transformed[3] != L'!' || transformed[4] != L'!')
        ExitProcess(0);
    ExitProcess(91);
}

#else

static void comparison_signs_and_equality(void) {
    static const wchar_t zed[] = {0x007a, 0};
    static const wchar_t high_80[] = {(wchar_t)0x0080, 0};
    static const wchar_t high_7fff[] = {(wchar_t)0x7fff, 0};
    static const wchar_t high_8000[] = {(wchar_t)0x8000, 0};

    if (!(wcscoll(L"Beta", L"alpha") < 0))
        ExitProcess(10);
    if (!(wcscoll(L"alpha", L"Beta") > 0))
        ExitProcess(11);
    if (wcscoll(L"Beta", L"Beta") != 0)
        ExitProcess(12);
    if (!(wcscoll(L"Bet", L"Beta") < 0))
        ExitProcess(13);
    if (!(wcscoll(zed, high_80) < 0))
        ExitProcess(14);
    if (!(wcscoll(high_7fff, high_8000) < 0))
        ExitProcess(15);
}

static void transformation_size_and_capacity(void) {
    wchar_t zero_output[] = {L'!', L'!'};
    wchar_t exact[] = {L'?', L'?', L'?', L'?', L'?', L'!'};
    wchar_t short_output[] = {L'?', L'?', L'?', L'!', L'!'};

    if (wcsxfrm(0, L"Beta", 0) != 4)
        ExitProcess(20);
    if (wcsxfrm(zero_output, L"Beta", 0) != 4)
        ExitProcess(21);
    if (zero_output[0] != L'!' || zero_output[1] != L'!')
        ExitProcess(22);

    if (wcsxfrm(exact, L"Beta", 5) != 4)
        ExitProcess(23);
    if (exact[0] != L'B' || exact[1] != L'e' || exact[2] != L't' ||
        exact[3] != L'a' || exact[4] != 0 || exact[5] != L'!')
        ExitProcess(24);

    // With too little capacity for the terminator the output content is
    // unspecified. The bounded contract is still exact: the length answer is
    // the untruncated length and no unit outside count may be written.
    if (wcsxfrm(short_output, L"Beta", 3) != 4)
        ExitProcess(25);
    if (short_output[3] != L'!' || short_output[4] != L'!')
        ExitProcess(26);
}

static void transformed_comparison_relation(void) {
    wchar_t beta[] = {0, 0, 0, 0, 0, 0};
    wchar_t alpha[] = {0, 0, 0, 0, 0, 0, 0};
    if (wcsxfrm(beta, L"Beta", 5) != 4 || wcsxfrm(alpha, L"alpha", 6) != 5)
        ExitProcess(30);
    if (!(wcscmp(beta, alpha) < 0) || !(wcscoll(L"Beta", L"alpha") < 0))
        ExitProcess(31);
    if (wcscmp(beta, beta) != 0 || wcscoll(L"Beta", L"Beta") != 0)
        ExitProcess(32);
    if (!(wcscmp(alpha, beta) > 0) || !(wcscoll(L"alpha", L"Beta") > 0))
        ExitProcess(33);
}

void entry(void) {
    comparison_signs_and_equality();
    transformation_size_and_capacity();
    transformed_comparison_relation();
    ExitProcess(0);
}

#endif
