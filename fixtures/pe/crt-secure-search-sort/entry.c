// SPDX-License-Identifier: GPL-3.0-or-later

typedef __SIZE_TYPE__ size_t;
typedef __UINTPTR_TYPE__ uintptr_t;
typedef int (*compare_fn)(void *, const void *, const void *);
typedef void (*invalid_handler)(const unsigned short *, const unsigned short *,
                                const unsigned short *, unsigned int, uintptr_t);

#define IMPORT __declspec(dllimport)
IMPORT void qsort_s(void *, size_t, size_t, compare_fn, void *);
IMPORT void *bsearch_s(const void *, const void *, size_t, size_t, compare_fn, void *);
IMPORT int *_errno(void);
IMPORT invalid_handler _set_invalid_parameter_handler(invalid_handler);
IMPORT __declspec(noreturn) void ExitProcess(unsigned int);

static unsigned handler_calls;
static unsigned comparator_calls;
static int direction = 1;

static void invalid_parameter(const unsigned short *expression, const unsigned short *function,
                              const unsigned short *file, unsigned int line, uintptr_t reserved) {
    (void)expression;
    (void)function;
    (void)file;
    (void)line;
    (void)reserved;
    ++handler_calls;
}

static int compare(void *context, const void *left, const void *right) {
    ++comparator_calls;
    if (context != &direction)
        ExitProcess(30);
    if (!left || !right)
        ExitProcess(31);
    int a = *(const int *)left;
    int b = *(const int *)right;
    return direction * ((a > b) - (a < b));
}

static void valid_calls(int *error) {
    int records[] = {7, 2, 5};
    int key = 5;
    int missing = 9;
    qsort_s(records, 3, sizeof records[0], compare, &direction);
    if (records[0] != 2 || records[1] != 5 || records[2] != 7 || !comparator_calls)
        ExitProcess(32);
    if (bsearch_s(&key, records, 3, sizeof records[0], compare, &direction) != &records[1] ||
        bsearch_s(&missing, records, 3, sizeof records[0], compare, &direction))
        ExitProcess(33);
    comparator_calls = 0;
    qsort_s(0, 0, sizeof records[0], compare, 0);
    if (bsearch_s(&key, 0, 0, sizeof records[0], compare, 0) ||
        comparator_calls || handler_calls || *error != 123)
        ExitProcess(34);
}

static void invalid_call(int *error, unsigned int test) {
    int records[] = {7, 2, 5};
    int key = 5;
    void *found = 0;
    switch (test) {
    case 1: qsort_s(0, 3, sizeof records[0], compare, &direction); break;
    case 2: qsort_s(records, 3, sizeof records[0], 0, &direction); break;
    case 3: qsort_s(records, 3, 0, compare, &direction); break;
    case 4: qsort_s(0, 0, 0, compare, 0); break;
    case 5: found = bsearch_s(0, records, 3, sizeof records[0], compare, &direction); break;
    case 6: found = bsearch_s(&key, 0, 3, sizeof records[0], compare, &direction); break;
    case 7: found = bsearch_s(&key, records, 3, sizeof records[0], 0, &direction); break;
    case 8: found = bsearch_s(&key, records, 3, 0, compare, &direction); break;
    case 9: found = bsearch_s(&key, 0, 0, 0, compare, 0); break;
    default: ExitProcess(35);
    }
    if (found || handler_calls != 1 || *error != 22 || comparator_calls ||
        records[0] != 7 || records[1] != 2 || records[2] != 5)
        ExitProcess(40 + test);
}

void entry(void) {
    int *error = _errno();
    *error = 123;
    invalid_handler previous = _set_invalid_parameter_handler(invalid_parameter);
    if (TEST_CASE == 0)
        valid_calls(error);
    else
        invalid_call(error, TEST_CASE);
    if (_set_invalid_parameter_handler(previous) != invalid_parameter)
        ExitProcess(36);
    ExitProcess(0);
}
