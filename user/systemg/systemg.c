/*
 *
 *       user/systemg/systemg.c
 *       Minimal systemd-compatible service manager running as PID 1
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#include "splibc.h"
#include "journal.h"

#define MAX_UNITS 32
#define MAX_DEPS 8
#define MAX_RUNTIME_DIRS 4
#define MAX_MOUNTS 64
#define MNT_DETACH 2
#define SOCK_PATH "/run/systemg.sock"
#define SHUTDOWN_LOG_PATH "/run/systemg-shutdown.log"
#define JOURNAL_QUEUE_CAP 128
#define JOURNAL_MSG_MAX   320

enum unit_type { TYPE_SIMPLE, TYPE_EXEC, TYPE_ONESHOT };
enum restart_policy { RESTART_NO, RESTART_ON_FAILURE, RESTART_ALWAYS };

struct unit {
    char name[64];
    char description[96];
    char exec[256];
    char after[MAX_DEPS][64];
    int after_count;
    char requires[MAX_DEPS][64];
    int requires_count;
    char wants[MAX_DEPS][64];
    int wants_count;
    int type;
    /* RemainAfterExit=: a finished oneshot stays active instead of going
     * back to inactive (systemd.service(5)). */
    int remain_after_exit;
    /* A oneshot whose start job is still running ("activating (start)"). */
    int activating;
    /* RuntimeDirectory=/RuntimeDirectoryMode= (systemd.exec(5)). */
    char runtime_dirs[MAX_RUNTIME_DIRS][64];
    int runtime_dir_count;
    mode_t runtime_dir_mode;
    int restart;
    int restart_sec;
    pid_t pid;
    int started;
    int failed;
    int pending_restart;
    int restarts;
    int ever_started;
    time_t started_at;
    int exit_status;
    u64 queue_ts;
    u64 start_ts;
    u64 active_ts;
    u64 duration_us;
};

static struct unit units[MAX_UNITS];
static int unit_count;
static volatile int child_changed;
static volatile int g_shutting_down;
static volatile u32 g_power_cmd = RB_POWER_OFF;
static int g_shutdown_log_enabled;
static u64 kernel_finish_usec;
static u64 userspace_start_usec;
static u64 userspace_finish_usec;
static const char *g_sock_path = SOCK_PATH;
static int g_target_reached;

/* ActiveState/SubState as systemctl shows them (systemd.unit(5)). */
static const char *unit_active_state(const struct unit *u) {
    if (u->activating) {
        return "activating";
    }
    if (u->pid > 0) {
        return "active";
    }
    if (u->failed) {
        return "failed";
    }
    if (u->type == TYPE_ONESHOT && u->remain_after_exit && u->started && u->ever_started) {
        return "active";
    }
    return "inactive";
}

static const char *unit_sub_state(const struct unit *u) {
    if (u->activating) {
        return "start";
    }
    if (u->pid > 0) {
        return "running";
    }
    if (u->failed) {
        return "failed";
    }
    if (u->type == TYPE_ONESHOT && u->remain_after_exit && u->started && u->ever_started) {
        return "exited";
    }
    return "dead";
}

static void child_handler(int signal_number) {
    (void)signal_number;
    child_changed = 1;
}

static void halt_signal_handler(int signal_number) {
    (void)signal_number;
    g_power_cmd = RB_HALT_SYSTEM;
    g_shutting_down = 1;
}

static void poweroff_signal_handler(int signal_number) {
    (void)signal_number;
    g_power_cmd = RB_POWER_OFF;
    g_shutting_down = 1;
}

static u64 get_monotonic_usec(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
        return (u64)ts.tv_sec * 1000000ULL + (u64)(ts.tv_nsec / 1000);
    }
    return 0;
}

static time_t get_uptime_seconds(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
        return ts.tv_sec;
    }
    return 0;
}

static u64 get_realtime_usec(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) == 0) {
        return (u64)ts.tv_sec * 1000000ULL + (u64)(ts.tv_nsec / 1000);
    }
    return 0;
}

struct early_journal_entry {
    u64 mono_us;
    u64 real_us;
    int priority;
    char unit[64];
    char message[JOURNAL_MSG_MAX];
};

static struct early_journal_entry journal_queue[JOURNAL_QUEUE_CAP];
static int journal_q_head;
static int journal_q_count;
static int journal_sock_fd = -1;

static void format_unit_name(char *dst, size_t cap, const char *name) {
    if (cap == 0) {
        return;
    }
    if (name == NULL || *name == 0) {
        snprintf(dst, cap, "systemg.service");
    } else if (strchr(name, '.') != NULL) {
        snprintf(dst, cap, "%s", name);
    } else {
        snprintf(dst, cap, "%s.service", name);
    }
}

static void sanitize_journal_message(char *dst, size_t cap, const char *src) {
    size_t d = 0;
    if (cap == 0) {
        return;
    }
    for (size_t s = 0; src[s] != 0 && d + 1 < cap; s++) {
        unsigned char c = (unsigned char)src[s];
        /* Strip ANSI CSI escape sequences (\033[...X) printed to console. */
        if (c == 0x1b && src[s + 1] == '[') {
            s += 2;
            while (src[s] != 0 && ((unsigned char)src[s] < 0x40 || (unsigned char)src[s] > 0x7e)) {
                s++;
            }
            if (src[s] == 0) {
                break;
            }
            continue;
        }
        if (c == '\n' || c == '\r') {
            dst[d++] = ' ';
            continue;
        }
        dst[d++] = (char)c;
    }
    while (d > 0 && dst[d - 1] == ' ') {
        d--;
    }
    dst[d] = 0;
}

static int try_send_journal_entry(const struct early_journal_entry *entry) {
    if (entry->message[0] == 0) {
        return 0;
    }
    if (journal_sock_fd < 0) {
        journal_sock_fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (journal_sock_fd < 0) {
            return -1;
        }
    }

    char packet[1024];
    int len = snprintf(packet, sizeof(packet),
                       "PRIORITY=%d\n"
                       "SYSLOG_FACILITY=%d\n"
                       "SYSLOG_IDENTIFIER=systemg\n"
                       "_COMM=systemg\n"
                       "_SYSTEMD_UNIT=%s\n"
                       "_PID=%d\n"
                       "_UID=0\n"
                       "_GID=0\n"
                       "_SOURCE_MONOTONIC_TIMESTAMP=%lu\n"
                       "_SOURCE_REALTIME_TIMESTAMP=%lu\n"
                       "MESSAGE=%s\n",
                       entry->priority & 7,
                       LOG_DAEMON >> 3,
                       entry->unit,
                       (int)getpid(),
                       (unsigned long)entry->mono_us,
                       (unsigned long)entry->real_us,
                       entry->message);
    if (len <= 0) {
        return -1;
    }
    if ((size_t)len >= sizeof(packet)) {
        len = (int)strlen(packet);
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", JOURNAL_SOCKET_PATH);

    if (sendto(journal_sock_fd, packet, (size_t)len, 0, &addr, sizeof(addr)) < 0) {
        return -1;
    }
    return 0;
}

static void flush_journal_queue(void) {
    while (journal_q_count > 0) {
        const struct early_journal_entry *entry = &journal_queue[journal_q_head];
        if (try_send_journal_entry(entry) < 0) {
            break;
        }
        journal_q_head = (journal_q_head + 1) % JOURNAL_QUEUE_CAP;
        journal_q_count--;
    }
}

static void journal_log(int priority, const char *unit_name, const char *format, ...) {
    char raw[JOURNAL_MSG_MAX];
    __builtin_va_list args;
    __builtin_va_start(args, format);
    vsnprintf(raw, sizeof(raw), format, args);
    __builtin_va_end(args);

    struct early_journal_entry entry;
    memset(&entry, 0, sizeof(entry));
    entry.mono_us = get_monotonic_usec();
    entry.real_us = get_realtime_usec();
    entry.priority = priority & 7;
    format_unit_name(entry.unit, sizeof(entry.unit), unit_name);
    sanitize_journal_message(entry.message, sizeof(entry.message), raw);
    if (entry.message[0] == 0) {
        return;
    }

    flush_journal_queue();
    if (journal_q_count == 0 && try_send_journal_entry(&entry) == 0) {
        return;
    }

    if (journal_q_count == JOURNAL_QUEUE_CAP) {
        journal_q_head = (journal_q_head + 1) % JOURNAL_QUEUE_CAP;
        journal_q_count--;
    }
    int tail = (journal_q_head + journal_q_count) % JOURNAL_QUEUE_CAP;
    journal_queue[tail] = entry;
    journal_q_count++;
}

static void print_unit_status(const char *tag, const char *action, const struct unit *unit, const char *suffix) {
    const char *sfx = suffix ? suffix : ".";
    int prio = LOG_INFO;
    if (strstr(action, "Failed") != NULL) {
        prio = LOG_ERR;
    } else if (strstr(action, "Dependency") != NULL) {
        prio = LOG_WARNING;
    }

    if (unit->description[0] != 0) {
        printf("%s %s %s.service \033[90m- %s\033[0m%s\n",
               tag, action, unit->name, unit->description, sfx);
        journal_log(prio, unit->name, "%s %s.service - %s%s",
                    action, unit->name, unit->description, sfx);
    } else {
        printf("%s %s %s.service%s\n",
               tag, action, unit->name, sfx);
        journal_log(prio, unit->name, "%s %s.service%s",
                    action, unit->name, sfx);
    }
}

static const char *exit_status_name(int status) {
    switch (status) {
    case 0: return "SUCCESS";
    case 1: return "FAILURE";
    case 2: return "INVALIDARGUMENT";
    case 3: return "NOTIMPLEMENTED";
    case 4: return "NOPERMISSION";
    case 5: return "NOTINSTALLED";
    case 6: return "NOTCONFIGURED";
    case 7: return "NOTRUNNING";
    case 203: return "EXEC";
    case 204: return "NOENT";
    case 205: return "NOMEM";
    default: return "UNKNOWN";
    }
}

static const char *signal_name(int signal_number) {
    switch (signal_number) {
    case SIGHUP: return "HUP";
    case SIGINT: return "INT";
    case SIGQUIT: return "QUIT";
    case SIGILL: return "ILL";
    case SIGTRAP: return "TRAP";
    case SIGABRT: return "ABRT";
    case SIGBUS: return "BUS";
    case SIGFPE: return "FPE";
    case SIGKILL: return "KILL";
    case SIGUSR1: return "USR1";
    case SIGSEGV: return "SEGV";
    case SIGUSR2: return "USR2";
    case SIGPIPE: return "PIPE";
    case SIGALRM: return "ALRM";
    case SIGTERM: return "TERM";
    case SIGCHLD: return "CHLD";
    case SIGCONT: return "CONT";
    case SIGSTOP: return "STOP";
    case SIGTSTP: return "TSTP";
    case SIGTTIN: return "TTIN";
    case SIGTTOU: return "TTOU";
    default: return "UNKNOWN";
    }
}

static void log_process_exit(const struct unit *unit, const char *kind, int status) {
    if (WIFEXITED(status)) {
        int code = WEXITSTATUS(status);
        int prio = (code == 0) ? LOG_INFO : LOG_WARNING;
        printf("systemg[1]: %s: %s exited, code=exited, status=%d/%s%s\n",
               unit->name, kind, code, exit_status_name(code),
               code == 0 ? " (success)" : "");
        journal_log(prio, unit->name, "%s: %s exited, code=exited, status=%d/%s%s",
                    unit->name, kind, code, exit_status_name(code),
                    code == 0 ? " (success)" : "");
    } else if (WIFSIGNALED(status)) {
        int signal_number = WTERMSIG(status);
        const char *reason = (status & 0x80) != 0 ? "dumped" : "killed";
        printf("systemg[1]: %s: %s exited, code=%s, status=%d/%s\n",
               unit->name, kind, reason, signal_number, signal_name(signal_number));
        journal_log(LOG_ERR, unit->name, "%s: %s exited, code=%s, status=%d/%s",
                    unit->name, kind, reason, signal_number, signal_name(signal_number));
    }
}

static char *trim(char *text) {
    while (*text == ' ' || *text == '\t' || *text == '\r') {
        text++;
    }
    char *end = text + strlen(text);
    while (end > text && (end[-1] == ' ' || end[-1] == '\t' || end[-1] == '\r'
                          || end[-1] == '\n')) {
        *--end = 0;
    }
    return text;
}

static void copy_name(char *destination, size_t size, const char *source) {
    size_t index = 0;
    while (index + 1 < size && source[index] != 0) {
        destination[index] = source[index];
        index++;
    }
    destination[index] = 0;
}

static void add_dependency(char list[MAX_DEPS][64], int *count, const char *value) {
    char buffer[256];
    copy_name(buffer, sizeof(buffer), value);
    char *cursor = buffer;
    while (*cursor != 0) {
        while (*cursor == ' ' || *cursor == '\t') {
            cursor++;
        }
        if (*cursor == 0) {
            break;
        }
        char *end = cursor;
        while (*end != 0 && *end != ' ' && *end != '\t') {
            end++;
        }
        char saved = *end;
        *end = 0;
        if (*count < MAX_DEPS) {
            char *dot = strchr(cursor, '.');
            if (dot != NULL) {
                *dot = 0;
            }
            copy_name(list[*count], 64, cursor);
            *count += 1;
        }
        *end = saved;
        cursor = end;
    }
}

/* RuntimeDirectory= takes space-separated relative paths below /run; an
 * empty assignment resets the list. Absolute paths and ".." are invalid. */
static void add_runtime_directories(struct unit *unit, const char *value) {
    char buffer[256];
    copy_name(buffer, sizeof(buffer), value);
    if (*trim(buffer) == 0) {
        unit->runtime_dir_count = 0;
        return;
    }
    char *cursor = buffer;
    while (*cursor != 0) {
        while (*cursor == ' ' || *cursor == '\t') {
            cursor++;
        }
        if (*cursor == 0) {
            break;
        }
        char *end = cursor;
        while (*end != 0 && *end != ' ' && *end != '\t') {
            end++;
        }
        char saved = *end;
        *end = 0;
        if (*cursor != '/' && strstr(cursor, "..") == NULL
            && unit->runtime_dir_count < MAX_RUNTIME_DIRS) {
            copy_name(unit->runtime_dirs[unit->runtime_dir_count], 64, cursor);
            unit->runtime_dir_count++;
        }
        *end = saved;
        cursor = end;
    }
}

/* Create /run/<dir> and any missing parents before the unit starts. */
static int create_runtime_directories(struct unit *unit) {
    for (int index = 0; index < unit->runtime_dir_count; index++) {
        char path[128];
        snprintf(path, sizeof(path), "/run/%s", unit->runtime_dirs[index]);
        for (char *slash = path + 5; (slash = strchr(slash, '/')) != NULL; slash++) {
            *slash = 0;
            mkdir(path, 0755);
            *slash = '/';
        }
        if (mkdir(path, unit->runtime_dir_mode) < 0 && errno != EEXIST) {
            int err = errno;
            journal_log(LOG_ERR, unit->name, "Failed to set up runtime directory %s: %s",
                        path, strerror(err));
            printf("systemg[1]: %s: Failed to set up runtime directory %s: %s\n",
                   unit->name, path, strerror(err));
            return -1;
        }
        chmod(path, unit->runtime_dir_mode);
    }
    return 0;
}

static void remove_tree(const char *path) {
    DIR *directory = opendir(path);
    if (directory != NULL) {
        struct dirent *entry;
        while ((entry = readdir(directory)) != NULL) {
            if (strcmp(entry->d_name, ".") == 0 || strcmp(entry->d_name, "..") == 0) {
                continue;
            }
            char child[256];
            snprintf(child, sizeof(child), "%s/%s", path, entry->d_name);
            if (entry->d_type == DT_DIR) {
                remove_tree(child);
            } else {
                unlink(child);
            }
        }
        closedir(directory);
    }
    rmdir(path);
}

/* RuntimeDirectoryPreserve=no: the directories go away with the unit. */
static void remove_runtime_directories(struct unit *unit) {
    for (int index = 0; index < unit->runtime_dir_count; index++) {
        char path[128];
        snprintf(path, sizeof(path), "/run/%s", unit->runtime_dirs[index]);
        remove_tree(path);
    }
}

/* Set the static hostname from /etc/hostname, as systemd does in PID 1:
 * the first line that is not a comment, if it is a valid name. */
static void setup_hostname(void) {
    int fd = open("/etc/hostname", O_RDONLY);
    if (fd < 0) {
        return;
    }
    char content[256];
    ssize_t count = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (count <= 0) {
        return;
    }
    content[count] = 0;
    char *line = content;
    while (line != NULL && *line != 0) {
        char *next = strchr(line, '\n');
        if (next != NULL) {
            *next++ = 0;
        }
        char *name = trim(line);
        if (*name != 0 && *name != '#') {
            size_t length = strlen(name);
            if (length <= 64 && sethostname(name, length) < 0) {
                printf("systemg[1]: Failed to set hostname to <%s>: %s\n", name, strerror(errno));
            } else if (length <= 64) {
                printf("Hostname set to <%s>.\n", name);
            }
            return;
        }
        line = next;
    }
}

static int unit_index(const char *name) {
    for (int index = 0; index < unit_count; index++) {
        if (strcmp(units[index].name, name) == 0) {
            return index;
        }
    }
    return -1;
}

static int load_unit(const char *path, const char *name) {
    int existing = unit_index(name);
    struct unit *unit;
    if (existing >= 0) {
        unit = &units[existing];
    } else {
        if (unit_count >= MAX_UNITS) {
            return -1;
        }
        unit = &units[unit_count];
        memset(unit, 0, sizeof(*unit));
        copy_name(unit->name, sizeof(unit->name), name);
        unit->restart = RESTART_NO;
        unit->restart_sec = 1;
        unit->queue_ts = get_monotonic_usec();
    }

    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    char content[4096];
    ssize_t count = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (count <= 0) {
        return -1;
    }
    content[count] = 0;

    unit->remain_after_exit = 0;
    unit->runtime_dir_count = 0;
    unit->runtime_dir_mode = 0755;
    int section = 0;
    char *line = content;
    while (line != NULL && *line != 0) {
        char *next = strchr(line, '\n');
        if (next != NULL) {
            *next = 0;
            next++;
        }
        char *text = trim(line);
        if (*text == '[') {
            if (strncmp(text, "[Unit]", 6) == 0) {
                section = 1;
            } else if (strncmp(text, "[Service]", 9) == 0) {
                section = 2;
            } else {
                section = 0;
            }
        } else if (*text != 0 && *text != '#') {
            char *equals = strchr(text, '=');
            if (equals != NULL) {
                *equals = 0;
                char *key = trim(text);
                char *value = trim(equals + 1);
                if (section == 1) {
                    if (strcmp(key, "Description") == 0) {
                        copy_name(unit->description, sizeof(unit->description), value);
                    } else if (strcmp(key, "After") == 0) {
                        add_dependency(unit->after, &unit->after_count, value);
                    } else if (strcmp(key, "Requires") == 0) {
                        add_dependency(unit->requires, &unit->requires_count, value);
                    } else if (strcmp(key, "Wants") == 0) {
                        add_dependency(unit->wants, &unit->wants_count, value);
                    }
                } else if (section == 2) {
                    if (strcmp(key, "ExecStart") == 0) {
                        copy_name(unit->exec, sizeof(unit->exec), value);
                    } else if (strcmp(key, "Type") == 0) {
                        if (strcmp(value, "oneshot") == 0) {
                            unit->type = TYPE_ONESHOT;
                        } else if (strcmp(value, "exec") == 0) {
                            unit->type = TYPE_EXEC;
                        } else {
                            unit->type = TYPE_SIMPLE;
                        }
                    } else if (strcmp(key, "Restart") == 0) {
                        if (strcmp(value, "always") == 0) {
                            unit->restart = RESTART_ALWAYS;
                        } else if (strcmp(value, "on-failure") == 0) {
                            unit->restart = RESTART_ON_FAILURE;
                        } else {
                            unit->restart = RESTART_NO;
                        }
                    } else if (strcmp(key, "RuntimeDirectory") == 0) {
                        add_runtime_directories(unit, value);
                    } else if (strcmp(key, "RuntimeDirectoryMode") == 0) {
                        unit->runtime_dir_mode = (mode_t)strtol(value, NULL, 8) & 07777;
                    } else if (strcmp(key, "RemainAfterExit") == 0) {
                        unit->remain_after_exit = strcmp(value, "yes") == 0 || strcmp(value, "true") == 0
                                                  || strcmp(value, "on") == 0 || strcmp(value, "1") == 0;
                    } else if (strcmp(key, "RestartSec") == 0) {
                        unit->restart_sec = atoi(value);
                    }
                }
            }
        }
        line = next;
    }
    if (unit->exec[0] == 0) {
        return -1;
    }
    if (existing < 0) {
        unit_count++;
    }
    return 0;
}

static void reload_all_units(void) {
    const char *dir_path = getenv("SPACEOS_SERVICES");
    if (dir_path == NULL || *dir_path == 0) {
        dir_path = "/etc/systemg";
    }
    DIR *directory = opendir(dir_path);
    if (directory == NULL) {
        return;
    }
    struct dirent *entry;
    while ((entry = readdir(directory)) != NULL) {
        if (entry->d_name[0] == '.') {
            continue;
        }
        size_t length = strlen(entry->d_name);
        if (length < 9 || strcmp(entry->d_name + length - 8, ".service") != 0) {
            continue;
        }
        char path[256];
        snprintf(path, sizeof(path), "%s/%s", dir_path, entry->d_name);
        char name[64];
        copy_name(name, sizeof(name), entry->d_name);
        name[length - 8] = 0;
        load_unit(path, name);
    }
    closedir(directory);
}

static int split_arguments(char *command, char *arguments[], int maximum) {
    int count = 0;
    char *cursor = command;
    while (*cursor != 0 && count + 1 < maximum) {
        while (*cursor == ' ' || *cursor == '\t') {
            cursor++;
        }
        if (*cursor == 0) {
            break;
        }
        char *start = cursor;
        int quoted = 0;
        char *write = cursor;
        while (*cursor != 0) {
            if (*cursor == '"') {
                quoted = !quoted;
                cursor++;
                continue;
            }
            if (!quoted && (*cursor == ' ' || *cursor == '\t')) {
                break;
            }
            *write++ = *cursor++;
        }
        if (*cursor != 0) {
            cursor++;
        }
        *write = 0;
        arguments[count++] = start;
    }
    arguments[count] = NULL;
    return count;
}

/* After= and Requires= order this unit behind the other's start job, which
 * for a oneshot lasts until its process exits (systemd.unit(5)). */
static int dependencies_ready(const struct unit *unit) {
    for (int index = 0; index < unit->after_count; index++) {
        int other = unit_index(unit->after[index]);
        if (other >= 0 && (!units[other].started || units[other].activating)) {
            return 0;
        }
    }
    for (int index = 0; index < unit->requires_count; index++) {
        int other = unit_index(unit->requires[index]);
        if (other >= 0 && (!units[other].started || units[other].activating)) {
            return 0;
        }
    }
    return 1;
}

/* Report how a oneshot start job ended, once its process has exited. */
static void finish_oneshot(struct unit *unit, int status) {
    unit->pid = 0;
    unit->activating = 0;
    unit->exit_status = status;
    unit->failed = !(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    log_process_exit(unit, "Main process", status);
    unit->active_ts = get_monotonic_usec();
    if (unit->active_ts >= unit->start_ts) {
        unit->duration_us = unit->active_ts - unit->start_ts;
    }
    if (unit->duration_us == 0) {
        unit->duration_us = 1;
    }
    if (unit->failed) {
        print_unit_status("[\033[1;31mFAILED\033[0m]", "Failed to start", unit, ".");
        printf("systemg[1]: %s: Failed with result 'exit-code'.\n", unit->name);
        journal_log(LOG_ERR, unit->name, "%s: Failed with result 'exit-code'.", unit->name);
    } else {
        print_unit_status("[  \033[1;32mOK\033[0m  ]", "Finished", unit, ".");
    }
    if (unit->failed || !unit->remain_after_exit) {
        remove_runtime_directories(unit);
    }
}

static pid_t start_unit(struct unit *unit) {
    if (unit->pid > 0) {
        return unit->pid;
    }
    unit->start_ts = get_monotonic_usec();
    char command[256];
    copy_name(command, sizeof(command), unit->exec);
    char *arguments[16];
    int count = split_arguments(command, arguments, 16);
    if (count == 0) {
        unit->failed = 1;
        journal_log(LOG_ERR, unit->name, "%s.service has no ExecStart command.", unit->name);
        return -1;
    }
    /* Like systemd's job_perform_on_unit(): "Starting..." is only shown for
     * a start job that outlives the call, i.e. a unit with an activating
     * phase (a oneshot here). A simple/exec service goes straight from
     * inactive to active and only gets "Started". */
    if (unit->type == TYPE_ONESHOT) {
        print_unit_status("        ", "Starting", unit, "...");
    }
    if (create_runtime_directories(unit) < 0) {
        unit->failed = 1;
        unit->started = 1;
        print_unit_status("[\033[1;31mFAILED\033[0m]", "Failed to start", unit, ".");
        return -1;
    }
    pid_t pid = fork();
    if (pid == 0) {
        for (int fd = 3; fd < 256; fd++) {
            close(fd);
        }
        journal_sock_fd = -1;
        /* getty/login creates its own session; a process-group leader cannot
         * call setsid(2).  Other services still get a private process group so
         * systemg can terminate their whole tree. */
        if (strcmp(unit->name, "console") != 0) {
            setpgid(0, 0);
        }
        signal(SIGINT, SIG_DFL);
        signal(SIGQUIT, SIG_DFL);
        signal(SIGTSTP, SIG_DFL);
        signal(SIGTTIN, SIG_DFL);
        signal(SIGTTOU, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        execvp(arguments[0], arguments);
        int err = errno;
        fprintf(2, "systemg: exec %s failed: %s\n", arguments[0], strerror(err));
        journal_log(LOG_ERR, unit->name, "Failed to execute %s: %s", arguments[0], strerror(err));
        _exit(127);
    }
    if (pid < 0) {
        int err = errno;
        printf("systemg: fork failed for %s\n", unit->name);
        journal_log(LOG_ERR, unit->name, "Fork failed for %s: %s", unit->name, strerror(err));
        unit->failed = 1;
        return -1;
    }
    unit->pid = pid;
    unit->started = 1;
    unit->ever_started = 1;
    unit->failed = 0;
    unit->pending_restart = 0;
    unit->started_at = get_uptime_seconds();
    if (strcmp(unit->name, "console") != 0) {
        setpgid(pid, pid);
    }
    if (unit->type != TYPE_ONESHOT) {
        unit->active_ts = get_monotonic_usec();
        if (unit->active_ts >= unit->start_ts) {
            unit->duration_us = unit->active_ts - unit->start_ts;
        }
        if (unit->duration_us == 0) {
            unit->duration_us = 1;
        }
        print_unit_status("[  \033[1;32mOK\033[0m  ]", "Started", unit, ".");
    }
    /* A oneshot stays "activating" until its process exits; the main loop
     * reaps it in finish_oneshot() and keeps serving the control socket
     * meanwhile, so the job may itself talk to systemg. */
    unit->activating = unit->type == TYPE_ONESHOT;
    return pid;
}

static int stop_unit(struct unit *unit) {
    unit->pending_restart = 0;
    unit->started = 0;
    if (unit->pid <= 0) {
        /* A finished RemainAfterExit= oneshot still owns its directories. */
        remove_runtime_directories(unit);
    }
    if (unit->pid > 0) {
        kill(unit->pid, SIGTERM);
        printf("systemg[1]: Stopping %s (PID %d)...\n", unit->name, (int)unit->pid);
        journal_log(LOG_INFO, unit->name, "Stopping %s (PID %d)...", unit->name, (int)unit->pid);
        return 0;
    }
    return 0;
}

static int restart_unit(struct unit *unit) {
    if (unit->pid > 0) {
        unit->pending_restart = 1;
        unit->started = 1;
        printf("systemg[1]: Restarting %s (PID %d)...\n", unit->name, (int)unit->pid);
        journal_log(LOG_INFO, unit->name, "Restarting %s (PID %d)...", unit->name, (int)unit->pid);
        kill(unit->pid, SIGTERM);
        return 0;
    } else {
        unit->pending_restart = 0;
        unit->restarts++;
        return start_unit(unit);
    }
}

/* Start every unit whose ordering dependencies are satisfied. Once nothing
 * is starting and nothing more can start, fail units whose Requires= never
 * came up and announce the default target, once. */
static void start_ready_units(void) {
    int progress = 1;
    while (progress) {
        progress = 0;
        for (int index = 0; index < unit_count; index++) {
            struct unit *unit = &units[index];
            if (unit->started) {
                continue;
            }
            for (int dependency = 0; dependency < unit->requires_count; dependency++) {
                int other = unit_index(unit->requires[dependency]);
                if (other >= 0 && units[other].started && !units[other].activating
                    && units[other].failed) {
                    print_unit_status("[\033[1;33mDEPEND\033[0m]", "Dependency failed for", unit, ".");
                    unit->failed = 1;
                    unit->started = 1;
                    break;
                }
            }
            if (unit->started || !dependencies_ready(unit)) {
                continue;
            }
            start_unit(unit);
            progress = 1;
        }
    }
    if (g_target_reached) {
        return;
    }
    for (int index = 0; index < unit_count; index++) {
        if (units[index].activating) {
            return;
        }
    }
    for (int index = 0; index < unit_count; index++) {
        struct unit *unit = &units[index];
        if (unit->started) {
            continue;
        }
        for (int dependency = 0; dependency < unit->requires_count; dependency++) {
            int other = unit_index(unit->requires[dependency]);
            if (other >= 0 && (!units[other].started || units[other].failed)) {
                print_unit_status("[\033[1;33mDEPEND\033[0m]", "Dependency failed for", unit, ".");
                unit->failed = 1;
                unit->started = 1;
                break;
            }
        }
    }
    g_target_reached = 1;
    userspace_finish_usec = get_monotonic_usec();
    int has_ddm = 0;
    int ddm_idx = unit_index("ddm");
    if (ddm_idx >= 0 && units[ddm_idx].started && !units[ddm_idx].failed) {
        has_ddm = 1;
    }
    if (has_ddm) {
        printf("[  \033[1;32mOK\033[0m  ] Reached target \033[1mGraphical Interface\033[0m \033[90m- graphical.target\033[0m.\n");
        journal_log(LOG_INFO, "graphical.target", "Reached target Graphical Interface - graphical.target.");
    } else {
        printf("[  \033[1;32mOK\033[0m  ] Reached target \033[1mMulti-User System\033[0m \033[90m- multi-user.target\033[0m.\n");
        journal_log(LOG_INFO, "multi-user.target", "Reached target Multi-User System - multi-user.target.");
    }
}

static struct unit *unit_for_pid(pid_t pid) {
    for (int index = 0; index < unit_count; index++) {
        if (units[index].pid == pid) {
            return &units[index];
        }
    }
    return NULL;
}

static int should_restart(const struct unit *unit) {
    if (g_shutting_down) {
        return 0;
    }
    if (unit->pending_restart) {
        return 1;
    }
    if (unit->restart == RESTART_ALWAYS) {
        return 1;
    }
    if (unit->restart == RESTART_ON_FAILURE && unit->failed) {
        return 1;
    }
    return 0;
}

/* Format and broadcast a shutdown telemetry line to console, journald, and
 * the temporary splash log in /run while enabled. */
static void shutdown_log(u64 shut_start_us, const char *tag, const char *fmt, ...) {
    char raw[320];
    __builtin_va_list args;
    __builtin_va_start(args, fmt);
    vsnprintf(raw, sizeof(raw), fmt, args);
    __builtin_va_end(args);

    u64 now_us = get_monotonic_usec();
    u64 elapsed_ms = (now_us >= shut_start_us) ? ((now_us - shut_start_us) / 1000ULL) : 0ULL;
    u64 secs = elapsed_ms / 1000ULL;
    u64 ms = elapsed_ms % 1000ULL;

    if (strcmp(tag, "OK") == 0 || strcmp(tag, "STOP") == 0) {
        printf("[  \033[1;32mOK\033[0m  ] %s\n", raw);
    } else if (strcmp(tag, "WARN") == 0) {
        printf("[\033[1;33mWARN\033[0m ] %s\n", raw);
    } else {
        printf("[\033[1;36m%-5s\033[0m] %s\n", tag, raw);
    }

    if (journal_sock_fd >= 0) {
        journal_log(LOG_INFO, "shutdown.target", "%s", raw);
    }

    if (g_shutdown_log_enabled) {
        int fd = open(SHUTDOWN_LOG_PATH, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
        if (fd >= 0) {
            char line[416];
            int n = snprintf(line, sizeof(line), "[%3llu.%03llus] [%-6s] %s\n",
                             (unsigned long long)secs, (unsigned long long)ms, tag, raw);
            if (n > 0) {
                write(fd, line, (size_t)n);
            }
            close(fd);
        }
    }
}

/* Stop one managed unit gracefully via SIGTERM, escalating to SIGKILL on
 * timeout, and return once its process has been reaped. */
static void stop_unit_and_wait(struct unit *unit, int timeout_ms, u64 shut_start_us) {
    if (unit == NULL) {
        return;
    }
    unit->pending_restart = 0;
    unit->started = 0;
    if (unit->pid <= 0) {
        return;
    }

    pid_t target_pid = unit->pid;
    const char *desc = unit->description[0] ? unit->description : unit->name;
    u64 step_start = get_monotonic_usec();
    shutdown_log(shut_start_us, "STOP", "Stopping %s.service - %s (PID %d)...",
                 unit->name, desc, (int)target_pid);

    kill(target_pid, SIGTERM);
    if (strcmp(unit->name, "console") == 0) {
        kill(target_pid, SIGHUP);
    }

    int status = 0;
    int reaped = 0;
    int escalated = 0;
    int waited_ms = 0;
    while (waited_ms < timeout_ms) {
        pid_t dead;
        while ((dead = waitpid(-1, &status, WNOHANG)) > 0) {
            if (dead == target_pid) {
                reaped = 1;
                break;
            }
            struct unit *other = unit_for_pid(dead);
            if (other != NULL) {
                other->pid = 0;
                other->exit_status = status;
            }
        }
        if (reaped) {
            break;
        }
        usleep(20000);
        waited_ms += 20;
    }

    if (!reaped) {
        escalated = 1;
        shutdown_log(shut_start_us, "WARN",
                     "%s.service did not exit in %dms; sending SIGKILL...",
                     unit->name, timeout_ms);
        if (strcmp(unit->name, "console") != 0) {
            kill(-target_pid, SIGKILL);
        }
        kill(target_pid, SIGKILL);
        int kill_wait = 0;
        while (kill_wait < 500) {
            pid_t dead = waitpid(target_pid, &status, WNOHANG);
            if (dead == target_pid || dead < 0) {
                reaped = 1;
                break;
            }
            usleep(20000);
            kill_wait += 20;
        }
    }

    unit->pid = 0;
    unit->exit_status = status;
    u64 step_end = get_monotonic_usec();
    u64 step_ms = (step_end >= step_start) ? ((step_end - step_start) / 1000ULL) : 0ULL;

    if (escalated) {
        shutdown_log(shut_start_us, "OK", "Stopped %s.service (SIGKILL, %llums).",
                     unit->name, (unsigned long long)step_ms);
    } else if (reaped && WIFEXITED(status)) {
        shutdown_log(shut_start_us, "OK", "Stopped %s.service (exit=%d, %llums).",
                     unit->name, WEXITSTATUS(status), (unsigned long long)step_ms);
    } else if (reaped && WIFSIGNALED(status)) {
        shutdown_log(shut_start_us, "OK", "Stopped %s.service (signal=%d, %llums).",
                     unit->name, WTERMSIG(status), (unsigned long long)step_ms);
    } else {
        shutdown_log(shut_start_us, "OK", "Deactivated %s.service (%llums).",
                     unit->name, (unsigned long long)step_ms);
    }
}

struct mount_entry {
    char device[64];
    char target[128];
    char fstype[32];
    int depth;
};

static int mount_path_depth(const char *path) {
    if (strcmp(path, "/") == 0) {
        return 0;
    }
    int depth = 0;
    for (const char *p = path; *p != 0; p++) {
        if (*p == '/') {
            depth++;
        }
    }
    return depth;
}

static size_t read_mounts_snapshot(struct mount_entry *entries, size_t max_entries) {
    int fd = open("/proc/mounts", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return 0;
    }
    char buf[4096];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) {
        return 0;
    }
    buf[n] = 0;

    size_t count = 0;
    char *line = buf;
    while (line != NULL && *line != 0 && count < max_entries) {
        char *next = strchr(line, '\n');
        if (next != NULL) {
            *next = 0;
            next++;
        }
        char *p = trim(line);
        if (*p != 0) {
            char *sp1 = strchr(p, ' ');
            char *sp2 = sp1 ? strchr(sp1 + 1, ' ') : NULL;
            char *sp3 = sp2 ? strchr(sp2 + 1, ' ') : NULL;
            if (sp1 && sp2) {
                *sp1 = 0;
                *sp2 = 0;
                if (sp3) {
                    *sp3 = 0;
                }
                struct mount_entry *e = &entries[count++];
                snprintf(e->device, sizeof(e->device), "%s", p);
                snprintf(e->target, sizeof(e->target), "%s", sp1 + 1);
                snprintf(e->fstype, sizeof(e->fstype), "%s", sp2 + 1);
                e->depth = mount_path_depth(e->target);
            }
        }
        line = next;
    }

    for (size_t i = 0; i < count; i++) {
        for (size_t j = i + 1; j < count; j++) {
            int swap = 0;
            if (entries[j].depth > entries[i].depth) {
                swap = 1;
            } else if (entries[j].depth == entries[i].depth &&
                       strlen(entries[j].target) > strlen(entries[i].target)) {
                swap = 1;
            }
            if (swap) {
                struct mount_entry tmp = entries[i];
                entries[i] = entries[j];
                entries[j] = tmp;
            }
        }
    }
    return count;
}

static int is_runtime_deferred_mount(const char *target) {
    return strcmp(target, "/") == 0 ||
           strcmp(target, "/dev") == 0 ||
           strcmp(target, "/proc") == 0 ||
           strcmp(target, "/run") == 0 ||
           strcmp(target, "/tmp") == 0;
}

/* Try unmounting one filesystem cleanly, logging every step. */
static void try_unmount_entry(const struct mount_entry *m, u64 shut_start_us, int console_only) {
    if (!console_only) {
        shutdown_log(shut_start_us, "UMOUNT", "Unmounting %s (%s on %s)...",
                     m->target, m->fstype, m->device);
    }
    int rc = umount2(m->target, 0);
    if (rc < 0 && errno == EBUSY) {
        rc = umount2(m->target, MNT_DETACH);
    }
    if (rc == 0) {
        if (console_only) {
            printf("[  \033[1;32mOK\033[0m  ] Unmounted %s (%s).\n", m->target, m->fstype);
        } else {
            shutdown_log(shut_start_us, "OK", "Unmounted %s (%s) cleanly.", m->target, m->fstype);
        }
    } else {
        int err = errno;
        if (console_only) {
            printf("[\033[1;33mWARN\033[0m ] Could not unmount %s: %s\n", m->target, strerror(err));
        } else {
            shutdown_log(shut_start_us, "WARN", "Deferred unmount %s: %s", m->target, strerror(err));
        }
    }
}

static void perform_shutdown(void) __attribute__((noreturn));
static void perform_shutdown(void) {
    u64 shut_start_us = get_monotonic_usec();
    int is_reboot = (g_power_cmd == RB_AUTOBOOT);
    int is_halt = (g_power_cmd == RB_HALT_SYSTEM);

    int ddm_idx = unit_index("ddm");
    int ddm_alive = (ddm_idx >= 0 && units[ddm_idx].pid > 0);
    int journal_idx = unit_index("journald");

    mkdir("/run", 0755);
    g_shutdown_log_enabled = 1;

    shutdown_log(shut_start_us, "TARGET", "Initiating %s sequence from PID 1 (systemg)...",
                 is_reboot ? "system reboot" : (is_halt ? "system halt" : "ACPI poweroff"));
    if (ddm_idx >= 0) {
        shutdown_log(shut_start_us, "OK", "Stopped target Graphical Interface (graphical.target).");
    }
    shutdown_log(shut_start_us, "OK", "Stopped target Multi-User System (multi-user.target).");
    shutdown_log(shut_start_us, "OK", "Reached target Shutdown (shutdown.target).");
    if (ddm_alive) {
        usleep(120000);
    }

    /* Stop all regular runtime services one by one in reverse order while
     * keeping ddm (and thus the splash display) and journald until later. */
    for (int i = unit_count - 1; i >= 0; i--) {
        if (i == ddm_idx || i == journal_idx) {
            continue;
        }
        struct unit *u = &units[i];
        if (u->pid > 0) {
            int timeout = (strcmp(u->name, "console") == 0) ? 450 : 1500;
            stop_unit_and_wait(u, timeout, shut_start_us);
            if (ddm_alive) {
                usleep(110000);
            }
        } else if (u->started) {
            u->started = 0;
            u->pending_restart = 0;
            shutdown_log(shut_start_us, "OK", "Stopped %s.service (inactive).", u->name);
        }
    }

    /* Flush buffered journal entries and stop journald cleanly. */
    if (journal_idx >= 0 && units[journal_idx].pid > 0) {
        shutdown_log(shut_start_us, "SYNC", "Flushing journald message queues...");
        flush_journal_queue();
        if (journal_sock_fd >= 0) {
            close(journal_sock_fd);
            journal_sock_fd = -1;
        }
        stop_unit_and_wait(&units[journal_idx], 1200, shut_start_us);
        if (ddm_alive) {
            usleep(100000);
        }
    } else if (journal_sock_fd >= 0) {
        close(journal_sock_fd);
        journal_sock_fd = -1;
    }

    /* Sync and run Pass 1 mount cleanup for virtual/aux filesystems. */
    shutdown_log(shut_start_us, "SYNC", "Synchronizing filesystems and VFS buffers...");
    sync();

    struct mount_entry mounts[MAX_MOUNTS];
    size_t mount_count = read_mounts_snapshot(mounts, MAX_MOUNTS);
    for (size_t i = 0; i < mount_count; i++) {
        if (is_runtime_deferred_mount(mounts[i].target)) {
            continue;
        }
        try_unmount_entry(&mounts[i], shut_start_us, 0);
        if (ddm_alive) {
            usleep(90000);
        }
    }

    shutdown_log(shut_start_us, "UMOUNT", "Staging /tmp, /run, /proc, /dev for post-display unmount...");
    shutdown_log(shut_start_us, "SYNC", "Finalizing pending disk writeback caches...");
    sync();

    /* Ensure graphical shutdown splash stays readable long enough to display
     * the full progress animation and mount cleanup log. */
    if (ddm_alive) {
        for (;;) {
            u64 now_us = get_monotonic_usec();
            u64 elapsed_ms = (now_us >= shut_start_us) ? ((now_us - shut_start_us) / 1000ULL) : 2500ULL;
            if (elapsed_ms >= 2500ULL) {
                break;
            }
            usleep(50000);
        }
    }

    shutdown_log(shut_start_us, "TARGET", "Reached target %s.",
                 is_reboot ? "Reboot (reboot.target)" : (is_halt ? "Halt (halt.target)" : "Power-Off (poweroff.target)"));
    shutdown_log(shut_start_us, "DONE", "%s",
                 is_reboot ? "Tearing down display manager & rebooting kernel..."
                           : (is_halt ? "Tearing down display manager & halting CPUs..."
                                      : "Tearing down display manager & powering off..."));
    if (ddm_alive) {
        usleep(350000);
    }

    /* Stop holding/opening /run before stopping ddm and unmounting /run. */
    g_shutdown_log_enabled = 0;
    if (ddm_idx >= 0 && units[ddm_idx].pid > 0) {
        stop_unit_and_wait(&units[ddm_idx], 2500, shut_start_us);
    }

    int reap_st = 0;
    while (waitpid(-1, &reap_st, WNOHANG) > 0) {
    }

    /* Pass 2: unmount remaining virtual/tmpfs mounts (/tmp, /run, /proc). */
    mount_count = read_mounts_snapshot(mounts, MAX_MOUNTS);
    int has_proc = 0;
    for (size_t i = 0; i < mount_count; i++) {
        if (strcmp(mounts[i].target, "/") == 0 || strcmp(mounts[i].target, "/dev") == 0) {
            continue;
        }
        if (strcmp(mounts[i].target, "/proc") == 0) {
            has_proc = 1;
            continue;
        }
        try_unmount_entry(&mounts[i], shut_start_us, 1);
    }
    if (has_proc) {
        struct mount_entry proc_entry;
        memset(&proc_entry, 0, sizeof(proc_entry));
        snprintf(proc_entry.target, sizeof(proc_entry.target), "/proc");
        snprintf(proc_entry.fstype, sizeof(proc_entry.fstype), "proc");
        try_unmount_entry(&proc_entry, shut_start_us, 1);
    }

    printf("[  \033[1;32mOK\033[0m  ] Flushed caches and unmounted virtual filesystems.\n");
    sync();
    sync();
    printf("systemg[1]: %s\n",
           is_reboot ? "Restarting system." : (is_halt ? "System halted." : "Power down."));
    usleep(80000);
    reboot((u32)g_power_cmd);
    for (;;) {
        pause();
    }
}

/* Handle systemctl IPC client command */
static void handle_ipc_client(int client_fd) {
    char req[512];
    ssize_t n = read(client_fd, req, sizeof(req) - 1);
    if (n <= 0) {
        return;
    }
    req[n] = 0;
    char *cmd = trim(req);

    char *arg = strchr(cmd, ' ');
    if (arg != NULL) {
        *arg = 0;
        arg = trim(arg + 1);
        size_t arg_len = strlen(arg);
        if (arg_len > 8 && strcmp(arg + arg_len - 8, ".service") == 0) {
            arg[arg_len - 8] = 0;
        }
    }

    if (strcmp(cmd, "TIMES") == 0 || strcmp(cmd, "TIMINGS") == 0) {
        u64 u_fin = (userspace_finish_usec > 0) ? userspace_finish_usec : get_monotonic_usec();
        dprintf(client_fd, "KERNEL_USEC:%llu\n", (unsigned long long)kernel_finish_usec);
        dprintf(client_fd, "USERSPACE_START_USEC:%llu\n", (unsigned long long)userspace_start_usec);
        dprintf(client_fd, "USERSPACE_FINISH_USEC:%llu\n", (unsigned long long)u_fin);
        dprintf(client_fd, "COUNT:%d\n", unit_count);
        for (int i = 0; i < unit_count; i++) {
            struct unit *u = &units[i];
            const char *state = unit_active_state(u);
            const char *sub = unit_sub_state(u);
            const char *type_str = (u->type == TYPE_ONESHOT) ? "oneshot"
                                 : ((u->type == TYPE_EXEC) ? "exec" : "simple");

            char after_buf[256];
            after_buf[0] = 0;
            for (int d = 0; d < u->after_count; d++) {
                if (d > 0) strcat(after_buf, ",");
                strcat(after_buf, u->after[d]);
            }

            char req_buf[256];
            req_buf[0] = 0;
            for (int d = 0; d < u->requires_count; d++) {
                if (d > 0) strcat(req_buf, ",");
                strcat(req_buf, u->requires[d]);
            }

            char wants_buf[256];
            wants_buf[0] = 0;
            for (int d = 0; d < u->wants_count; d++) {
                if (d > 0) strcat(wants_buf, ",");
                strcat(wants_buf, u->wants[d]);
            }

            dprintf(client_fd, "UNIT:%s|%s|%s|%s|%d|%llu|%llu|%llu|%llu|%s|%s|%s|%s\n",
                    u->name, type_str, state, sub, (int)u->pid,
                    (unsigned long long)u->queue_ts,
                    (unsigned long long)u->start_ts,
                    (unsigned long long)u->active_ts,
                    (unsigned long long)u->duration_us,
                    after_buf, req_buf, wants_buf,
                    u->description);
        }
        return;
    }

    if (strcmp(cmd, "DUMP") == 0) {
        time_t now = get_uptime_seconds();
        u64 u_fin = (userspace_finish_usec > 0) ? userspace_finish_usec : get_monotonic_usec();
        u64 k_ms = kernel_finish_usec / 1000;
        u64 u_ms = (u_fin > userspace_start_usec)
                       ? ((u_fin - userspace_start_usec) / 1000)
                       : 0;
        u64 tot_ms = k_ms + u_ms;
        dprintf(client_fd, "--- Manager State ---\n");
        dprintf(client_fd, "PID: 1\n");
        dprintf(client_fd, "Socket: %s\n", g_sock_path);
        dprintf(client_fd, "Kernel startup: %llu.%03llus\n", (unsigned long long)(k_ms / 1000), (unsigned long long)(k_ms % 1000));
        dprintf(client_fd, "Userspace startup: %llu.%03llus\n", (unsigned long long)(u_ms / 1000), (unsigned long long)(u_ms % 1000));
        dprintf(client_fd, "Total startup: %llu.%03llus\n", (unsigned long long)(tot_ms / 1000), (unsigned long long)(tot_ms % 1000));
        dprintf(client_fd, "Uptime: %lds\n", (long)now);
        dprintf(client_fd, "Units loaded: %d\n\n", unit_count);

        for (int i = 0; i < unit_count; i++) {
            struct unit *u = &units[i];
            if (arg != NULL && *arg != 0) {
                if (strstr(u->name, arg) == NULL && strstr(u->description, arg) == NULL) {
                    continue;
                }
            }
            char state[48];
            snprintf(state, sizeof(state), "%s (%s)", unit_active_state(u),
                     u->failed ? "Result: exit-code" : unit_sub_state(u));
            const char *type_str = (u->type == TYPE_ONESHOT) ? "oneshot"
                                 : ((u->type == TYPE_EXEC) ? "exec" : "simple");
            const char *rst_str = (u->restart == RESTART_ALWAYS) ? "always"
                                : ((u->restart == RESTART_ON_FAILURE) ? "on-failure" : "no");

            dprintf(client_fd, "--- Unit %s.service ---\n", u->name);
            dprintf(client_fd, "  Description: %s\n", u->description);
            dprintf(client_fd, "  Loaded: /etc/systemg/%s.service\n", u->name);
            dprintf(client_fd, "  Type: %s\n", type_str);
            dprintf(client_fd, "  State: %s\n", state);
            dprintf(client_fd, "  Main PID: %d\n", (int)u->pid);
            dprintf(client_fd, "  Exit status: %s (%d)\n", exit_status_name(u->exit_status), u->exit_status);
            dprintf(client_fd, "  Restart policy: %s (delay %ds)\n", rst_str, u->restart_sec);
            dprintf(client_fd, "  Restarts: %d\n", u->restarts);
            dprintf(client_fd, "  ExecStart: %s\n", u->exec);

            u64 q_ms = u->queue_ts / 1000;
            u64 s_ms = u->start_ts / 1000;
            u64 a_ms = u->active_ts / 1000;
            u64 d_ms = u->duration_us / 1000;
            dprintf(client_fd, "  Timeline: queued at %llu.%03llus, started at %llu.%03llus, active at %llu.%03llus (+%llums)\n",
                    (unsigned long long)(q_ms / 1000), (unsigned long long)(q_ms % 1000),
                    (unsigned long long)(s_ms / 1000), (unsigned long long)(s_ms % 1000),
                    (unsigned long long)(a_ms / 1000), (unsigned long long)(a_ms % 1000),
                    (unsigned long long)d_ms);

            dprintf(client_fd, "  After:");
            if (u->after_count == 0) {
                dprintf(client_fd, " (none)");
            } else {
                for (int d = 0; d < u->after_count; d++) {
                    dprintf(client_fd, " %s.service", u->after[d]);
                }
            }
            dprintf(client_fd, "\n");

            dprintf(client_fd, "  Requires:");
            if (u->requires_count == 0) {
                dprintf(client_fd, " (none)");
            } else {
                for (int d = 0; d < u->requires_count; d++) {
                    dprintf(client_fd, " %s.service", u->requires[d]);
                }
            }
            dprintf(client_fd, "\n");

            dprintf(client_fd, "  Wants:");
            if (u->wants_count == 0) {
                dprintf(client_fd, " (none)");
            } else {
                for (int d = 0; d < u->wants_count; d++) {
                    dprintf(client_fd, " %s.service", u->wants[d]);
                }
            }
            dprintf(client_fd, "\n\n");
        }
        return;
    }

    char resp[4096];
    resp[0] = 0;

    if (strcmp(cmd, "LIST") == 0) {
        int offset = snprintf(resp, sizeof(resp), "COUNT:%d\n", unit_count);
        for (int i = 0; i < unit_count && offset < (int)sizeof(resp) - 128; i++) {
            struct unit *u = &units[i];
            const char *state = unit_active_state(u);
            const char *sub = unit_sub_state(u);
            offset += snprintf(resp + offset, sizeof(resp) - offset,
                               "%s.service|loaded|%s|%s|%d|%s\n",
                               u->name, state, sub, (int)u->pid, u->description);
        }
    } else if (strcmp(cmd, "STATUS") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "ERR:unit name required\n");
        } else {
            int idx = unit_index(arg);
            if (idx < 0) {
                snprintf(resp, sizeof(resp), "ERR:unit not found\n");
            } else {
                struct unit *u = &units[idx];
                char state[48];
                snprintf(state, sizeof(state), "%s (%s)", unit_active_state(u),
                         u->failed ? "Result: exit-code" : unit_sub_state(u));
                time_t now = get_uptime_seconds();
                time_t uptime = (u->started_at > 0 && now >= u->started_at) ? (now - u->started_at) : 0;
                snprintf(resp, sizeof(resp),
                         "NAME:%s.service\n"
                         "DESC:%s\n"
                         "LOADED:loaded (/etc/systemg/%s.service; enabled)\n"
                         "STATE:%s\n"
                         "PID:%d\n"
                         "EXEC:%s\n"
                         "UPTIME:%ld\n"
                         "RESTARTS:%d\n"
                         "EXIT_CODE:%d\n",
                         u->name, u->description, u->name, state, (int)u->pid, u->exec,
                         (long)uptime, u->restarts, u->exit_status);
            }
        }
    } else if (strcmp(cmd, "START") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "ERR:unit name required\n");
        } else {
            int idx = unit_index(arg);
            if (idx < 0) {
                snprintf(resp, sizeof(resp), "ERR:unit not found\n");
            } else {
                start_unit(&units[idx]);
                snprintf(resp, sizeof(resp), "OK\n");
            }
        }
    } else if (strcmp(cmd, "STOP") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "ERR:unit name required\n");
        } else {
            int idx = unit_index(arg);
            if (idx < 0) {
                snprintf(resp, sizeof(resp), "ERR:unit not found\n");
            } else {
                stop_unit(&units[idx]);
                snprintf(resp, sizeof(resp), "OK\n");
            }
        }
    } else if (strcmp(cmd, "RESTART") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "ERR:unit name required\n");
        } else {
            int idx = unit_index(arg);
            if (idx < 0) {
                snprintf(resp, sizeof(resp), "ERR:unit not found\n");
            } else {
                restart_unit(&units[idx]);
                snprintf(resp, sizeof(resp), "OK\n");
            }
        }
    } else if (strcmp(cmd, "IS_ACTIVE") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "inactive\n");
        } else {
            int idx = unit_index(arg);
            snprintf(resp, sizeof(resp), "%s\n", idx >= 0 ? unit_active_state(&units[idx]) : "inactive");
        }
    } else if (strcmp(cmd, "IS_FAILED") == 0) {
        if (arg == NULL || *arg == 0) {
            snprintf(resp, sizeof(resp), "unknown\n");
        } else {
            int idx = unit_index(arg);
            if (idx >= 0 && units[idx].failed) {
                snprintf(resp, sizeof(resp), "failed\n");
            } else {
                snprintf(resp, sizeof(resp), "active\n");
            }
        }
    } else if (strcmp(cmd, "RELOAD") == 0) {
        reload_all_units();
        journal_log(LOG_INFO, "systemg.service", "Reloaded unit configuration.");
        snprintf(resp, sizeof(resp), "OK\n");
    } else if (strcmp(cmd, "POWEROFF") == 0) {
        g_power_cmd = RB_POWER_OFF;
        g_shutting_down = 1;
        snprintf(resp, sizeof(resp), "OK\n");
    } else if (strcmp(cmd, "REBOOT") == 0) {
        g_power_cmd = RB_AUTOBOOT;
        g_shutting_down = 1;
        snprintf(resp, sizeof(resp), "OK\n");
    } else if (strcmp(cmd, "HALT") == 0) {
        g_power_cmd = RB_HALT_SYSTEM;
        g_shutting_down = 1;
        snprintf(resp, sizeof(resp), "OK\n");
    } else {
        snprintf(resp, sizeof(resp), "ERR:unknown command\n");
    }

    write(client_fd, resp, strlen(resp));
}

/* Load the modules listed in /etc/modules through the Linux finit_module(2)
 * syscall. Failures are reported but do not abort PID 1. */
static void load_kernel_modules(void) {
    int fd = open("/etc/modules", O_RDONLY);
    if (fd < 0) {
        return;
    }
    char content[2048];
    ssize_t count = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (count <= 0) {
        return;
    }
    content[count] = 0;
    char *line = content;
    while (line != NULL && *line != 0) {
        char *next = strchr(line, '\n');
        if (next != NULL) {
            *next = 0;
            next++;
        }
        char *name = trim(line);
        if (*name != 0 && *name != '#') {
            char path[256];
            snprintf(path, sizeof(path), "/lib/modules/%s.ko", name);
            int image = open(path, O_RDONLY | O_CLOEXEC);
            if (image < 0) {
                int err = errno;
                printf("systemg[1]: Failed to open kernel module %s: %s\n",
                       path, strerror(err));
                journal_log(LOG_WARNING, "systemg.service",
                            "Failed to open kernel module %s: %s", path, strerror(err));
            } else {
                int result = finit_module(image, "", 0);
                int err = errno;
                close(image);
                if (result < 0) {
                    printf("systemg[1]: Failed to load kernel module %s: %s\n",
                           name, strerror(err));
                    journal_log(LOG_ERR, "systemg.service",
                                "Failed to load kernel module %s: %s", name, strerror(err));
                } else {
                    printf("systemg[1]: Loaded kernel module %s\n", name);
                    journal_log(LOG_INFO, "systemg.service",
                                "Loaded kernel module %s.", name);
                }
            }
        }
        line = next;
    }
}

#include <init_mounts.h>

int main(int argc, char **argv, char **envp) {
    if (init_mounts()) {
        printf("PID 1: early mount failed (errno %d)\n", errno);
        return 1;
    }
    (void)argc;
    (void)argv;
    (void)envp;
    kernel_finish_usec = get_monotonic_usec();
    userspace_start_usec = kernel_finish_usec;
    int console = open("/dev/console", O_RDWR);
    if (console >= 0) {
        dup2(console, 0);
        dup2(console, 1);
        dup2(console, 2);
        if (console > 2) {
            close(console);
        }
    }
    setenv("PATH", "/bin:/sbin:/usr/bin", 1);
    setenv("HOME", "/root", 1);
    signal(SIGCHLD, child_handler);
    signal(SIGUSR1, halt_signal_handler);
    signal(SIGUSR2, poweroff_signal_handler);
    signal(SIGINT, SIG_IGN);
    signal(SIGQUIT, SIG_IGN);
    signal(SIGTERM, SIG_IGN);
    signal(SIGTSTP, SIG_IGN);
    signal(SIGTTIN, SIG_IGN);
    signal(SIGTTOU, SIG_IGN);
    printf("SYSTEMG_OK pid=%d\n", getpid());
    journal_log(LOG_INFO, "systemg.service",
                "SpaceOS systemg PID %d initialized.", (int)getpid());
    setup_hostname();
    load_kernel_modules();

    /* Initialize control socket */
    const char *env_sock = getenv("SYSTEMG_SOCK");
    if (env_sock != NULL && *env_sock != 0) {
        g_sock_path = env_sock;
    } else {
        mkdir("/run", 0755);
    }
    unlink(g_sock_path);
    int server_fd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (server_fd >= 0) {
        struct sockaddr_un sun;
        memset(&sun, 0, sizeof(sun));
        sun.sun_family = AF_UNIX;
        copy_name(sun.sun_path, sizeof(sun.sun_path), g_sock_path);
        if (bind(server_fd, &sun, sizeof(sun)) == 0) {
            listen(server_fd, 8);
        } else {
            close(server_fd);
            server_fd = -1;
        }
    }

    reload_all_units();
    start_ready_units();
    flush_journal_queue();

    for (;;) {
        if (g_shutting_down) {
            if (server_fd >= 0) {
                close(server_fd);
                server_fd = -1;
            }
            unlink(g_sock_path);
            perform_shutdown();
        }
        flush_journal_queue();
        int status = 0;
        pid_t pid;
        while ((pid = waitpid(-1, &status, WNOHANG | WUNTRACED | WCONTINUED)) > 0) {
            if (WIFSTOPPED(status)) {
                continue;
            }
            if (WIFCONTINUED(status)) {
                continue;
            }
            struct unit *unit = unit_for_pid(pid);
            if (unit != NULL && unit->activating) {
                finish_oneshot(unit, status);
                if (should_restart(unit)) {
                    unit->pending_restart = 1;
                }
            } else if (unit != NULL) {
                unit->pid = 0;
                remove_runtime_directories(unit);
                unit->exit_status = status;
                unit->failed = !(WIFEXITED(status) && WEXITSTATUS(status) == 0);
                log_process_exit(unit, "Main process", status);
                if (unit->failed) {
                    printf("systemg[1]: %s: Failed with result 'exit-code'.\n",
                           unit->name);
                    journal_log(LOG_ERR, unit->name,
                                "%s: Failed with result 'exit-code'.", unit->name);
                } else {
                    printf("systemg[1]: %s: Deactivated successfully.\n", unit->name);
                    journal_log(LOG_INFO, unit->name,
                                "%s: Deactivated successfully.", unit->name);
                }
                print_unit_status("[  \033[1;32mOK\033[0m  ]", "Stopped", unit, ".");
                if (should_restart(unit)) {
                    unit->pending_restart = 1;
                }
            }
        }
        for (int index = 0; index < unit_count; index++) {
            struct unit *unit = &units[index];
            if (unit->pid == 0 && unit->started && should_restart(unit)) {
                unit->restarts += 1;
                printf("systemg[1]: %s: Scheduled restart job, restart counter is at %d.\n",
                       unit->name, unit->restarts);
                journal_log(LOG_NOTICE, unit->name,
                            "%s: Scheduled restart job, restart counter is at %d.",
                            unit->name, unit->restarts);
                sleep((unsigned int)unit->restart_sec);
                start_unit(unit);
            }
        }
        start_ready_units();
        flush_journal_queue();

        /* Poll IPC server socket with 100ms timeout */
        if (server_fd >= 0) {
            struct pollfd pfd;
            pfd.fd = server_fd;
            pfd.events = POLLIN;
            pfd.revents = 0;
            int r = poll(&pfd, 1, 100);
            if (r > 0 && (pfd.revents & POLLIN)) {
                int client_fd = accept(server_fd, NULL, NULL);
                if (client_fd >= 0) {
                    handle_ipc_client(client_fd);
                    close(client_fd);
                }
            }
        } else {
            usleep(100000);
        }
        if (g_shutting_down) {
            if (server_fd >= 0) {
                close(server_fd);
                server_fd = -1;
            }
            unlink(g_sock_path);
            perform_shutdown();
        }
        child_changed = 0;
    }
}
