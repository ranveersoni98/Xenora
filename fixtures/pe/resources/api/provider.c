// SPDX-License-Identifier: GPL-3.0-or-later
// The PE linker supplies __ImageBase for this image. The initialized pointer
// is absolute and must follow the image's DIR64 relocation if the base moves.
extern unsigned char __ImageBase;
static unsigned char *volatile image_base = &__ImageBase;

__declspec(dllexport) void *ResourceModuleBase(void) {
    return image_base;
}
