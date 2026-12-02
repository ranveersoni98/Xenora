// SPDX-License-Identifier: GPL-3.0-or-later

// Pure guest-visible attach/detach evidence for a shared dependency.
static unsigned int attaches;
static unsigned int root_detaches;
static unsigned int *detach_probe;

extern "C" __declspec(dllexport) unsigned int SharedValue() { return 37; }
extern "C" __declspec(dllexport) unsigned int AttachCount() { return attaches; }
extern "C" __declspec(dllexport) void RecordRootDetach() { ++root_detaches; }
extern "C" __declspec(dllexport) unsigned int RootDetachCount() { return root_detaches; }
extern "C" __declspec(dllexport) void ArmDetach(unsigned int *probe) { detach_probe = probe; }

extern "C" int DllMain(void *, unsigned int reason, void *) {
    if (reason == 1)
        ++attaches;
    else if (reason == 0 && detach_probe)
        ++*detach_probe;
    return 1;
}
