// Polling supplies no sleep assertions. An unreadable signal vetoes admission.
#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#include <ctype.h>
#include <limits.h>
#include <math.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <fcntl.h>
#include <unistd.h>

#define INSTALLATION "/Library/CitrusBorrowed"

static id property(const char *service, CFStringRef name) {
    io_service_t device = IOServiceGetMatchingService(kIOMainPortDefault,
                                                      IOServiceMatching(service));
    if (!device) return nil;
    id result = CFBridgingRelease(IORegistryEntryCreateCFProperty(
        device, name, kCFAllocatorDefault, 0));
    IOObjectRelease(device);
    return result;
}

struct MemorySample {
    unsigned long long kib;
    bool partial;
};

static struct MemorySample serviceMemory(void) {
    // Include detached workers and daemons under the dedicated service UID.
    char command[96];
    snprintf(command, sizeof(command), "LC_ALL=C /bin/ps -U %u -o rss=", (unsigned)getuid());
    FILE *samples = popen(command, "r");
    if (!samples) return (struct MemorySample){.partial = true};

    struct MemorySample memory = {0};
    char row[128];
    while (fgets(row, sizeof(row), samples)) {
        const char *start = row + strspn(row, " \t");
        char *end;
        errno = 0;
        unsigned long long kib = strtoull(start, &end, 10);
        if (!isdigit((unsigned char)*start) || errno || end[strspn(end, " \t\r\n")]) {
            memory.partial = true;
            continue;
        }
        memory.kib += kib > ULLONG_MAX - memory.kib ? ULLONG_MAX - memory.kib : kib;
    }
    if (ferror(samples)) memory.partial = true;
    if (pclose(samples)) memory.partial = true;
    return memory;
}

static const char *memoryHold(struct MemorySample memory, unsigned long long limit, bool leased) {
    if (memory.kib > limit) return "memory-limit";
    if (memory.kib == 0 && !leased) return "memory-unavailable";
    return NULL;
}

// The owner always keeps OWNER_GIB of the physical memory (lead, 23.12). The signed
// limits only lower the ceilings.
#define OWNER_GIB 12
static int memoryCap(unsigned long long physical, bool full, int gib) {
    int cap = full ? 36 : 24;
    if (gib > 0 && gib < cap) cap = gib;
    int spare = physical > OWNER_GIB ? (int)physical - OWNER_GIB : 1;
    return spare < cap ? spare : cap;
}

static const char *reason = "unknown";
static int blocked(const char *why) { reason = why; return 0; }

// The console user owns /dev/console. Apple's ps can read its task counters from
// the Citrus service account. Only the numeric CPU column is collected.
static double ownerCores(uid_t uid) {
    if (uid == 0 || uid == getuid()) return 0;
    char command[96];
    snprintf(command, sizeof(command), "LC_ALL=C /bin/ps -U %u -o pcpu=", (unsigned)uid);
    FILE *samples = popen(command, "r");
    if (!samples) return -1;
    double percent = 0, sample;
    int result;
    while ((result = fscanf(samples, "%lf", &sample)) == 1) {
        if (!isfinite(sample) || sample < 0) {
            percent = -1;
            break;
        }
        percent += sample;
    }
    if (pclose(samples) != 0 || result != EOF || !isfinite(percent)) return -1;
    return percent < 0 ? -1 : percent / 100;
}

enum OwnerLoad { OWNER_UNKNOWN, OWNER_LIGHT, OWNER_HEAVY, OWNER_BUSY };
#define OWNER_BUSY_CORES 4.5
#define OWNER_BUSY_SECONDS 45
#define OWNER_SAMPLE_SECONDS 5
#define OWNER_MAX_GAP_SECONDS 20
struct OwnerSample {
    uid_t uid;
    time_t at;
    time_t heavySince;
    bool measured;
};

static enum OwnerLoad ownerState(struct OwnerSample sample) {
    if (!sample.measured) return OWNER_UNKNOWN;
    if (!sample.heavySince) return OWNER_LIGHT;
    return sample.at - sample.heavySince >= OWNER_BUSY_SECONDS ? OWNER_BUSY : OWNER_HEAVY;
}

static int acBudget(enum OwnerLoad load, long long idle) {
    if (load == OWNER_BUSY) return 0;
    return idle > 600000000000LL && load == OWNER_LIGHT ? 13 : 8;
}

static struct OwnerSample ownerSample(struct OwnerSample previous, uid_t uid, time_t now, double cores) {
    struct OwnerSample next = {.uid = uid, .at = now, .measured = cores >= 0};
    if (cores > OWNER_BUSY_CORES) {
        bool continuous = previous.uid == uid && previous.heavySince > 0
            && previous.heavySince <= previous.at && now >= previous.at
            && now - previous.at <= OWNER_MAX_GAP_SECONDS;
        next.heavySince = continuous ? previous.heavySince : now;
    }
    return next;
}

// Slot probes share a sample so concurrent claims cannot create a busy window.
static enum OwnerLoad ownerLoad(void) {
    struct stat console, state;
    struct timespec now;
    if (stat("/dev/console", &console) || clock_gettime(CLOCK_MONOTONIC, &now)) return OWNER_UNKNOWN;
    const char *home = getenv("HOME");
    if (!home || *home != '/' || strlen(home) >= 900) return OWNER_UNKNOWN;
    char path[1024];
    snprintf(path, sizeof(path), "%s/.owner-cpu-v2", home);
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return OWNER_UNKNOWN;
    if (fstat(fd, &state) || !S_ISREG(state.st_mode) || state.st_uid != getuid() || flock(fd, LOCK_EX)) {
        close(fd);
        return OWNER_UNKNOWN;
    }
    struct OwnerSample sample = {0};
    if (pread(fd, &sample, sizeof(sample), 0) != sizeof(sample)) sample = (struct OwnerSample){0};
    if (!sample.at || sample.uid != console.st_uid || now.tv_sec < sample.at ||
        now.tv_sec - sample.at >= OWNER_SAMPLE_SECONDS) {
        sample = ownerSample(sample, console.st_uid, now.tv_sec, ownerCores(console.st_uid));
        if (pwrite(fd, &sample, sizeof(sample), 0) != sizeof(sample)) sample = (struct OwnerSample){0};
    }
    close(fd);
    return ownerState(sample);
}

static bool registered(void) {
    const char *root = getenv("CITRUS_BORROWED_ROOT");
    if (!root) root = INSTALLATION;
    if (*root != '/' || strlen(root) > 950) return blocked("registration-root");
    char path[1024];
    struct stat flag;
    snprintf(path, sizeof(path), "%s/control/paused", root);
    if (lstat(path, &flag) == 0) return blocked("paused");
    if (errno != ENOENT) return blocked("control-unreadable");
    snprintf(path, sizeof(path), "%s/session/registered", root);
    if (lstat(path, &flag) || !S_ISREG(flag.st_mode))
        return blocked("registration-missing");
    time_t now = time(NULL);
    if (now < flag.st_mtime || now - flag.st_mtime > 25) return blocked("registration-expired");
    struct timeval wake = {0};
    size_t size = sizeof(wake);
    if (sysctlbyname("kern.waketime", &wake, &size, NULL, 0) ||
        flag.st_mtime <= wake.tv_sec) return blocked("awaiting-post-wake-registration");
    return true;
}

// Read the internal battery charge from a single IOKit snapshot, without sleep
// assertions. The level alone sets the budget, on the adapter too (owner, hub 23309).
enum { POWER_UNKNOWN = -2 };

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
    if (!CFEqual(power, CFSTR(kIOPSACPowerValue)) && !CFEqual(power, CFSTR(kIOPSBatteryPowerValue)))
        return POWER_UNKNOWN;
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

// Thresholds in the owner's control directory: "FULL LOW", for example "50 30".
// FULL and above: the adapter budget. LOW to FULL-1: six cores. Below LOW: two.
#define BATTERY_FULL 50
#define BATTERY_LOW 30
#define BATTERY_MID_CORES 6
#define BATTERY_MIN_CORES 2

static bool batteryLevels(const char *path, int *full, int *low) {
    *full = BATTERY_FULL;
    *low = BATTERY_LOW;
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT;
    struct stat info;
    char text[32] = {0};
    ssize_t length = -1;
    if (fstat(fd, &info) == 0 && S_ISREG(info.st_mode) && info.st_size < (off_t)sizeof(text))
        length = read(fd, text, sizeof(text) - 1);
    close(fd);
    if (length < 0) return false;
    int a, b, used = 0;
    if (sscanf(text, " %d %d %n", &a, &b, &used) != 2 || used != length) return false;
    if (b < 0 || a > 100 || b > a) return false;
    *full = a;
    *low = b;
    return true;
}

static int batteryCores(int percent, int full, int low) {
    if (percent >= full) return 0;
    return percent >= low ? BATTERY_MID_CORES : BATTERY_MIN_CORES;
}

// 0 keeps the adapter budget, a positive value caps the cores, -1 holds.
static int batteryBudget(int percent) {
    static char detail[24];
    int full, low;
    if (!batteryLevels(CONTROL "battery", &full, &low)) {
        blocked("battery-settings");
        return -1;
    }
    snprintf(detail, sizeof(detail), "battery=%d", percent);
    reason = detail;
    return batteryCores(percent, full, low);
}

static int ready(int group) {
    int power = powerSource();
    if (power == POWER_UNKNOWN) return blocked("power-unavailable");
    int battery = batteryBudget(power);
    if (battery < 0) return 0;
    NSProcessInfo *info = NSProcessInfo.processInfo;
    if (info.thermalState >= NSProcessInfoThermalStateSerious) return blocked("thermal");
    if (info.activeProcessorCount < info.processorCount) return blocked("active-cpus-below-capacity");
    NSNumber *closed = property("IOPMrootDomain", CFSTR("AppleClamshellState"));
    if (![closed isKindOfClass:NSNumber.class]) return blocked("lid-unavailable");
    if (closed.boolValue) return blocked("lid-closed");
    NSNumber *idle = property("IOHIDSystem", CFSTR("HIDIdleTime"));
    if (![idle isKindOfClass:NSNumber.class]) return blocked("hid-unavailable");
    // The fixed probe measures owner CPU for new claims. The sandboxed probe
    // tightens its result and cannot access the fixed probe's sample file.
    const char *condition = getenv("CITRUS_CONDITION_ONLY");
    bool conditionOnly = condition && strcmp(condition, "1") == 0;
    enum OwnerLoad load = group || conditionOnly ? OWNER_LIGHT : ownerLoad();
    if (load == OWNER_BUSY) return blocked("owner-busy");
    int cores = acBudget(load, idle.longLongValue);
    if (battery && battery < cores) cores = battery;
    bool full = cores == 13;
    // The fixed probe reads the signed limits from its environment and owns
    // the RSS check. The sandboxed condition need not enumerate processes.
    if (!conditionOnly) {
        int cap = memoryCap(info.physicalMemory >> 30, full,
                            setting(full ? "CITRUS_IDLE_GIB" : "CITRUS_ACTIVE_GIB"));
        unsigned long long limit = (unsigned long long)cap << 20;
        struct MemorySample memory = serviceMemory();
        fprintf(stderr, "memory rss_kib=%llu limit_kib=%llu sample=%s\n", memory.kib, limit,
                memory.kib == 0 ? "unavailable" : memory.partial ? "partial" : "complete");
        const char *hold = memoryHold(memory, limit, group != 0);
        if (hold) return blocked(hold);
    }
    if (battery && cores == battery) fprintf(stderr, "%s\n", reason);
    printf("%d\n", cores);
    return 1;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc != 2) return 1;
        if (!strcmp(argv[1], "self-test")) {
            // MacBook owner CPU readings at four-second intervals (hub 13914).
            const double observed[] = {79.7, 47.8, 42.3, 39.9, 26.7, 32.9};
            struct OwnerSample light = {0};
            for (size_t i = 0; i < sizeof(observed) / sizeof(*observed); i++) {
                light = ownerSample(light, 501, 100 + 4 * (time_t)i, observed[i] / 100);
                if (acBudget(ownerState(light), 0) != 8) return 1;
            }
            if (acBudget(ownerState(light), 601000000000LL) != 13) return 1;
            struct OwnerSample s = {0};
            s = ownerSample(s, 501, 100, 5);
            if (ownerState(s) != OWNER_HEAVY) return 1;
            s = ownerSample(s, 501, 115, 5);
            s = ownerSample(s, 501, 130, 5);
            if (ownerState(ownerSample(s, 501, 144, 5)) != OWNER_HEAVY) return 1;
            if (ownerState(ownerSample(s, 501, 145, 5)) != OWNER_BUSY) return 1;
            if (ownerState(ownerSample(s, 501, 145, 0.7)) != OWNER_LIGHT) return 1;
            if (ownerState(ownerSample(s, 501, 145, -1)) != OWNER_UNKNOWN) return 1;
            if (ownerState(ownerSample(s, 501, 160, 5)) != OWNER_HEAVY) return 1;
            if (ownerState(ownerSample(s, 502, 145, 5)) != OWNER_HEAVY) return 1;
            if (batteryCores(100, 50, 30) != 0 || batteryCores(50, 50, 30) != 0) return 1;
            if (batteryCores(49, 50, 30) != 6 || batteryCores(30, 50, 30) != 6) return 1;
            if (batteryCores(29, 50, 30) != 2 || batteryCores(0, 50, 30) != 2) return 1;
            int full, low;
            if (!batteryLevels(CONTROL "battery", &full, &low)) return 1;
            if (memoryHold((struct MemorySample){0}, 100, true)) return 1;
            if (!memoryHold((struct MemorySample){0}, 100, false)) return 1;
            if (memoryHold((struct MemorySample){.kib = 83, .partial = true}, 100, true)) return 1;
            if (!memoryHold((struct MemorySample){.kib = 101, .partial = true}, 100, true)) return 1;
            if (memoryCap(24, false, 24) != 12 || memoryCap(24, true, 36) != 12) return 1;
            if (memoryCap(36, false, 24) != 24 || memoryCap(48, true, 36) != 36) return 1;
            if (memoryCap(48, true, 18) != 18 || memoryCap(8, true, 36) != 1) return 1;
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
