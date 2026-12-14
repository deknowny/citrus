// Polling supplies no sleep assertions. An unreadable signal vetoes admission.
#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#include <libproc.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <mach/mach.h>
#include <fcntl.h>
#include <unistd.h>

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

// The owner's CPU, not the load average (14.12): the agent and its jobs run at Nice 20,
// so the kernel books their time as nice ticks. User and system ticks are everyone else.
// Two snapshots 400 ms apart; the result is in cores.
static bool cpuTicks(unsigned long long ticks[CPU_STATE_MAX]) {
    host_cpu_load_info_data_t info;
    mach_msg_type_number_t count = HOST_CPU_LOAD_INFO_COUNT;
    if (host_statistics(mach_host_self(), HOST_CPU_LOAD_INFO, (host_info_t)&info, &count) != KERN_SUCCESS)
        return false;
    for (int i = 0; i < CPU_STATE_MAX; i++) ticks[i] = info.cpu_ticks[i];
    return true;
}

static double ownerCores(void) {
    unsigned long long a[CPU_STATE_MAX], b[CPU_STATE_MAX];
    if (!cpuTicks(a)) return -1;
    usleep(400000);
    if (!cpuTicks(b)) return -1;
    unsigned long long total = 0;
    for (int i = 0; i < CPU_STATE_MAX; i++) total += b[i] - a[i];
    if (!total) return -1;
    unsigned long long owner = (b[CPU_STATE_USER] - a[CPU_STATE_USER]) + (b[CPU_STATE_SYSTEM] - a[CPU_STATE_SYSTEM]);
    return (double)owner / total * NSProcessInfo.processInfo.activeProcessorCount;
}

// A busy owner holds new claims for 45 s after the last busy sample (hysteresis). The stamp
// lives in the service account's home; without it the hold covers only the current sample.
#define OWNER_BUSY_CORES 4.0
#define OWNER_HOLD_SECONDS 45
static bool ownerBusy(time_t now) {
    const char *home = getenv("HOME");
    char stamp[1024] = "";
    if (home && *home == '/' && strlen(home) < 900) snprintf(stamp, sizeof(stamp), "%s/.owner-busy", home);
    struct stat last;
    bool held = *stamp && stat(stamp, &last) == 0 && now - last.st_mtime < OWNER_HOLD_SECONDS && now >= last.st_mtime;
    double cores = ownerCores();
    if (cores < 0) return true;
    if (cores > OWNER_BUSY_CORES) {
        if (*stamp) {
            int fd = open(stamp, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0600);
            if (fd >= 0) close(fd);
        }
        return true;
    }
    return held;
}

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
    // Only a new claim waits for a busy owner. A running job keeps its budget whatever the
    // load: it is the job's own work (Nice 20, low-priority IO), and stopping it wastes the
    // transfer and the build. Power, lid, heat, pause and memory still stop it.
    if (!group && ownerBusy(now)) return blocked("owner-busy");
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
