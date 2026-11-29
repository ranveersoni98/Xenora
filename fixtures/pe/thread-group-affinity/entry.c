// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for the bounded synthetic one-processor topology.
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef void *handle;

struct group_affinity {
    u64 mask;
    u16 group;
    u16 reserved[3];
};

_Static_assert(sizeof(struct group_affinity) == 16, "Win64 GROUP_AFFINITY size");
_Static_assert(__builtin_offsetof(struct group_affinity, group) == 8, "group offset");
_Static_assert(__builtin_offsetof(struct group_affinity, reserved) == 10, "reserved offset");

struct guarded {
    u64 before;
    struct group_affinity affinity;
    u64 after;
};

#define IMPORT __declspec(dllimport)
IMPORT handle GetCurrentThread(void);
IMPORT int GetThreadGroupAffinity(handle thread, struct group_affinity *affinity);
IMPORT int SetThreadGroupAffinity(handle thread, const struct group_affinity *requested,
                                  struct group_affinity *previous);
IMPORT u32 GetLastError(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)
#define BEFORE 0x13579bdf2468ace0ull
#define AFTER 0xfdb97531eca86420ull
#define INVALID_PARAMETER 87

static int is_single_cpu(const struct group_affinity *affinity) {
    return affinity->mask == 1 && affinity->group == 0 &&
        affinity->reserved[0] == 0 && affinity->reserved[1] == 0 && affinity->reserved[2] == 0;
}

static void expect_refused(handle thread, const struct group_affinity *requested) {
    struct guarded previous = {BEFORE, {~0ull, 0xffff, {0xabcd, 0x1234, 0xbeef}}, AFTER};
    CHECK(!SetThreadGroupAffinity(thread, requested, &previous.affinity));
    CHECK(GetLastError() == INVALID_PARAMETER);
    CHECK(previous.before == BEFORE && previous.after == AFTER);
    CHECK(previous.affinity.mask == ~0ull && previous.affinity.group == 0xffff);
    CHECK(previous.affinity.reserved[0] == 0xabcd &&
          previous.affinity.reserved[1] == 0x1234 && previous.affinity.reserved[2] == 0xbeef);
}

void entry(void) {
    handle thread = GetCurrentThread();
    struct guarded current = {BEFORE, {~0ull, 0xffff, {1, 2, 3}}, AFTER};
    CHECK(GetThreadGroupAffinity(thread, &current.affinity));
    CHECK(is_single_cpu(&current.affinity));
    CHECK(current.before == BEFORE && current.after == AFTER);

    const struct group_affinity requested = {1, 0, {0, 0, 0}};
    struct guarded previous = {BEFORE, {~0ull, 0xffff, {1, 2, 3}}, AFTER};
    CHECK(SetThreadGroupAffinity(thread, &requested, &previous.affinity));
    CHECK(is_single_cpu(&previous.affinity));
    CHECK(previous.before == BEFORE && previous.after == AFTER);
    CHECK(SetThreadGroupAffinity(thread, &requested, 0));

    const struct group_affinity empty_mask = {0, 0, {0, 0, 0}};
    const struct group_affinity other_cpu = {2, 0, {0, 0, 0}};
    const struct group_affinity other_group = {1, 1, {0, 0, 0}};
    expect_refused(thread, &empty_mask);
    expect_refused(thread, &other_cpu);
    expect_refused(thread, &other_group);

    current.affinity.mask = 0;
    CHECK(GetThreadGroupAffinity(thread, &current.affinity));
    CHECK(is_single_cpu(&current.affinity));
    CHECK(current.before == BEFORE && current.after == AFTER);
    ExitProcess(0);
}
