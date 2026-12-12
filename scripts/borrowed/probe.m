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
    if (group <= 1) return false;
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

static const char *reason = "unknown";
static int blocked(const char *why) { reason = why; return 0; }

static bool registered(void) {
    struct stat flag;
    if (lstat(CONTROL "paused", &flag) == 0) return blocked("paused");
    if (errno != ENOENT) return blocked("control-unreadable");
    if (lstat("/Library/CitrusBorrowed/session/registered", &flag) || !S_ISREG(flag.st_mode))
        return blocked("registration-missing");
    time_t now = time(NULL);
    if (now < flag.st_mtime || now - flag.st_mtime > 25) return blocked("registration-expired");
    struct timeval wake = {0};
    size_t size = sizeof(wake);
    if (sysctlbyname("kern.waketime", &wake, &size, NULL, 0) ||
        flag.st_mtime <= wake.tv_sec) return blocked("awaiting-post-wake-registration");
    return true;
}

// Read AC state and capacity from a single IOKit snapshot, without sleep assertions.
enum { AC = -1, POWER_UNKNOWN = -2 };

static int chargePercent(NSDictionary *source) {
    NSNumber *current = source[@kIOPSCurrentCapacityKey];
    NSNumber *maximum = source[@kIOPSMaxCapacityKey];
    if (![current isKindOfClass:NSNumber.class] || ![maximum isKindOfClass:NSNumber.class] ||
        maximum.intValue <= 0 || current.intValue < 0 || current.intValue > maximum.intValue)
        return POWER_UNKNOWN;
    return (int)(100LL * current.intValue / maximum.intValue);
}

static int readSnapshot(CFTypeRef ps) {
    CFStringRef power = IOPSGetProvidingPowerSourceType(ps);
    if (!power) return POWER_UNKNOWN;
    if (CFEqual(power, CFSTR(kIOPSACPowerValue))) return AC;
    if (!CFEqual(power, CFSTR(kIOPSBatteryPowerValue))) return POWER_UNKNOWN;
    NSArray *sources = CFBridgingRelease(IOPSCopyPowerSourcesList(ps));
    for (id item in sources) {
        NSDictionary *source = (__bridge NSDictionary *)IOPSGetPowerSourceDescription(
            ps, (__bridge CFTypeRef)item);
        if ([source[@kIOPSTypeKey] isEqual:@kIOPSInternalBatteryType])
            return chargePercent(source);
    }
    return POWER_UNKNOWN;
}

static int powerSource(void) {
    CFTypeRef ps = IOPSCopyPowerSourcesInfo();
    if (!ps) return POWER_UNKNOWN;
    int value = readSnapshot(ps);
    CFRelease(ps);
    return value;
}

static int setting(const char *key) {
    const char *s = getenv(key);
    if (!s) return 50;
    if (!*s || strlen(s) > 3 || strspn(s, "0123456789") != strlen(s)) return -1;
    return atoi(s);
}

static int batteryBudget(int percent) {
    static char detail[24];
    int minimum = setting("CITRUS_BATTERY_MIN_PERCENT");
    int share = setting("CITRUS_BATTERY_CORE_PERCENT");
    if (minimum < 0 || minimum > 100 || (share != 25 && share != 50 && share != 75))
        return blocked("battery-settings");
    snprintf(detail, sizeof(detail), "battery=%d", percent);
    reason = detail;
    return percent > minimum ? 8 * share / 100 : 0;
}

static int ready(int group) {
    time_t now = time(NULL);
    int power = powerSource();
    if (power == POWER_UNKNOWN) return blocked("power-unavailable");
    int battery = power == AC ? 0 : batteryBudget(power);
    if (power != AC && !battery) return 0;
    NSProcessInfo *info = NSProcessInfo.processInfo;
    if (info.thermalState >= NSProcessInfoThermalStateSerious) return blocked("thermal");
    if (info.activeProcessorCount < 14) return blocked("active-cpus-below-14");
    NSNumber *closed = property("IOPMrootDomain", CFSTR("AppleClamshellState"));
    if (![closed isKindOfClass:NSNumber.class]) return blocked("lid-unavailable");
    if (closed.boolValue) return blocked("lid-closed");
    NSNumber *idle = property("IOHIDSystem", CFSTR("HIDIdleTime"));
    if (![idle isKindOfClass:NSNumber.class]) return blocked("hid-unavailable");
    struct tm local;
    if (!localtime_r(&now, &local)) return blocked("time-unavailable");
    bool full = !battery && (idle.longLongValue > 600000000000LL || local.tm_hour < 7);
    int cores = battery ? battery : (full ? 13 : 8);
    double load = 0;
    if (getloadavg(&load, 1) != 1) return blocked("load-unavailable");
    if (load > 12 + (group ? cores : 0)) return blocked("high-load");
    // All slots are children of the same Citrus process. Include every worker,
    // even after setsid(), in one shared RSS budget, also before a new claim.
    int cap = full ? 18 : 14;
    int gib = setting(full ? "CITRUS_IDLE_GIB" : "CITRUS_ACTIVE_GIB");
    if (gib > 0 && gib < cap) cap = gib;
    if (!withinMemory(getppid(), (unsigned long long)cap << 30)) return blocked("memory-limit-or-unreadable");
    if (battery) fprintf(stderr, "%s\n", reason);
    printf("%d\n", cores);
    return 1;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc != 2) return 1;
        if (!strcmp(argv[1], "self-test")) {
            if (batteryBudget(50) != 0 || !withinMemory(getppid(), 18ULL << 30)) return 1;
            puts("CITRUS_CONDITION_READY");
            return 0;
        }
        if (!registered()) {
            fprintf(stderr, "%s\n", reason);
            return 1;
        }
        if (!strcmp(argv[1], "registered") || ready(atoi(argv[1]))) return 0;
        fprintf(stderr, "%s\n", reason);
        return 2; // Fresh LAN registration. Heartbeat only, no work.
    }
}
