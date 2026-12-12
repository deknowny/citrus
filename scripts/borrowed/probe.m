// Polling supplies no sleep assertions. An unreadable signal vetoes admission.
#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#include <libproc.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/time.h>

#define CONTROL "/Library/CitrusBorrowed/control/"

static id property(const char *service, CFStringRef name) {
    io_service_t device = IOServiceGetMatchingService(kIOMainPortDefault,
                                                      IOServiceMatching(service));
    if (!device) return nil;
    id result = CFBridgingRelease(IORegistryEntryCreateCFProperty(
        device, name, kCFAllocatorDefault, 0));
    IOObjectRelease(device);
    return result;
}

static bool withinMemory(int group, unsigned long long bytes) {
    if (!group) return true;
    pid_t pids[1024];
    // Citrus local workers call setsid(). Include their descendants too.
    pids[0] = group;
    int count = 1;
    for (int i = 0; i < count; i++) {
        int length = proc_listchildpids(pids[i], pids + count, (1024 - count) * sizeof(pid_t));
        if (length < 0 || length >= (1024 - count)) return false;
        count += length;
        struct proc_taskinfo task;
        if (proc_pidinfo(pids[i], PROC_PIDTASKINFO, 0, &task, sizeof(task)) != sizeof(task)) {
            if (errno == ESRCH) continue;
            return false;
        }
        if (task.pti_resident_size > bytes) return false;
        bytes -= task.pti_resident_size;
    }
    return true;
}

static bool registered(void) {
    struct stat flag;
    if (lstat(CONTROL "paused", &flag) == 0 || errno != ENOENT) return 0;
    if (lstat("/Library/CitrusBorrowed/session/registered", &flag) || !S_ISREG(flag.st_mode)) return 0;
    time_t now = time(NULL);
    if (now < flag.st_mtime || now - flag.st_mtime > 25) return 0;
    struct timeval wake = {0};
    size_t size = sizeof(wake);
    if (sysctlbyname("kern.waketime", &wake, &size, NULL, 0) ||
        flag.st_mtime <= wake.tv_sec) return 0;
    return true;
}

static int ready(int group) {
    if (!registered()) return 0;
    time_t now = time(NULL);
    NSProcessInfo *info = NSProcessInfo.processInfo;
    if (info.thermalState >= NSProcessInfoThermalStateSerious ||
        info.activeProcessorCount < 14) return 0;
    CFTypeRef ps = IOPSCopyPowerSourcesInfo();
    if (!ps) return 0;
    CFStringRef power = IOPSGetProvidingPowerSourceType(ps);
    bool ac = power && CFEqual(power, CFSTR(kIOPSACPowerValue));
    CFRelease(ps);
    if (!ac) return 0;
    NSNumber *closed = property("IOPMrootDomain", CFSTR("AppleClamshellState"));
    if (![closed isKindOfClass:NSNumber.class] || closed.boolValue) return 0;
    NSNumber *idle = property("IOHIDSystem", CFSTR("HIDIdleTime"));
    if (![idle isKindOfClass:NSNumber.class]) return 0;
    struct tm local;
    if (!localtime_r(&now, &local)) return 0;
    bool full = idle.longLongValue > 600000000000LL || local.tm_hour < 7;
    int cores = full ? 13 : 8;
    double load = 0;
    if (getloadavg(&load, 1) != 1 || load > 12 + (group ? cores : 0)) return 0;
    if (!withinMemory(group, (full ? 18ULL : 14ULL) << 30)) return 0;
    printf("%d\n", cores);
    return 1;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc == 2 && !strcmp(argv[1], "registered")) return registered() ? 0 : 1;
        return argc == 2 && ready(atoi(argv[1])) ? 0 : 1;
    }
}
