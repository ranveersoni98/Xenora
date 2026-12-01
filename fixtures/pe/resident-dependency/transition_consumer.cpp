// SPDX-License-Identifier: GPL-3.0-or-later
extern "C" __declspec(dllimport) unsigned int TransitionValue();
extern "C" __declspec(dllexport) unsigned int UseTransition() { return TransitionValue(); }
