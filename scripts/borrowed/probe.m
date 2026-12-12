// A successful sample prints performance-core count. Unknowns veto admission.
#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#include <sys/sysctl.h>
#include <sys/time.h>

static int ready(long minutes) {
    if (minutes < 1 || minutes > 1440) return 0;
    NSProcessInfo *info = NSProcessInfo.processInfo;
    if (info.thermalState != NSProcessInfoThermalStateNominal ||
        info.lowPowerModeEnabled) return 0;
    CFTypeRef ps = IOPSCopyPowerSourcesInfo();
    if (!ps) return 0;
    CFStringRef power = IOPSGetProvidingPowerSourceType(ps);
    bool ac = power && CFEqual(power, CFSTR(kIOPSACPowerValue));
    CFRelease(ps);
    if (!ac) return 0;

    struct timeval wake = {0};
    size_t size = sizeof(wake);
    if (sysctlbyname("kern.waketime", &wake, &size, NULL, 0) ||
        time(NULL) - wake.tv_sec <= 60 * minutes ||
        info.systemUptime <= 60 * minutes) return 0;
    io_service_t hid = IOServiceGetMatchingService(kIOMainPortDefault,
        IOServiceMatching("IOHIDSystem"));
    if (!hid) return 0;
    id idle = CFBridgingRelease(IORegistryEntryCreateCFProperty(hid,
        CFSTR("HIDIdleTime"), kCFAllocatorDefault, 0));
    IOObjectRelease(hid);
    if (![idle isKindOfClass:NSNumber.class] ||
        [idle longLongValue] <= minutes * 60000000000LL) return 0;
    int cores = 0;
    size = sizeof(cores);
    double load = 0;
    if (sysctlbyname("hw.perflevel0.physicalcpu", &cores, &size, NULL, 0) ||
        cores < 2 || getloadavg(&load, 1) != 1 ||
        load >= info.activeProcessorCount * 0.75) return 0;
    return cores;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        int n = argc == 2 ? ready(strtol(argv[1], NULL, 10)) : 0;
        if (n) printf("%d\n", n);
        return n ? 0 : 1;
    }
}
