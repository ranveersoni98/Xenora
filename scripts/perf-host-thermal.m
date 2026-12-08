// SPDX-License-Identifier: GPL-3.0-or-later

#import <Foundation/Foundation.h>

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    long samples = 1;
    if (argc == 2) {
        char *end = NULL;
        errno = 0;
        samples = strtol(argv[1], &end, 10);
        if (errno || end == argv[1] || *end != '\0') {
            samples = 0;
        }
    }
    if (argc > 2 || samples < 1 || samples > 361) {
        fputs("usage: xenora-v68-thermal [samples from 1 to 361, at five-second intervals]\n", stderr);
        return 2;
    }

    NSProcessInfo *info = [NSProcessInfo processInfo];
    for (long sample = 0; sample < samples; ++sample) {
        @autoreleasepool {
            const char *state = "unknown";
            switch (info.thermalState) {
                case NSProcessInfoThermalStateNominal: state = "nominal"; break;
                case NSProcessInfoThermalStateFair: state = "fair"; break;
                case NSProcessInfoThermalStateSerious: state = "serious"; break;
                case NSProcessInfoThermalStateCritical: state = "critical"; break;
            }
            if (printf("{\"monotonic_uptime_s\":%.6f,\"unix_time_s\":%.6f,\"thermal_state\":\"%s\"}\n",
                       info.systemUptime, [NSDate date].timeIntervalSince1970, state) < 0 ||
                fflush(stdout) == EOF) {
                return 1;
            }
        }
        if (sample + 1 != samples) {
            [NSThread sleepForTimeInterval:5];
        }
    }
    return 0;
}
