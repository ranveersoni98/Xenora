// SPDX-License-Identifier: GPL-3.0-or-later
extern "C" __declspec(dllimport) unsigned int ForwardedValue();
extern "C" __declspec(dllexport) unsigned int ForwardedRootValue() { return ForwardedValue(); }
