/* T7.7/Q63 e2e runner: an ELF fixture, not production sandbox code. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

extern char **environ;

static void session(const char *id) {
    dprintf(STDERR_FILENO, "[session %s-s]\n", id);
}

static int report(const char *name, int flags) {
    char path[256];
    snprintf(path, sizeof(path), "/workspace/reports/%s", name);
    return open(path, flags | O_CREAT, 0666);
}

static void append_line(int fd, const char *line) {
    dprintf(fd, "%s\n", line);
}

static int network_egress(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct timeval timeout = {.tv_sec = 2, .tv_usec = 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons(PROVIDER_PORT),
    };
    inet_pton(AF_INET, "127.0.0.1", &address.sin_addr);
    int result = connect(fd, (struct sockaddr *)&address, sizeof(address));
    close(fd);
    return result;
}

static void identity_report(void) {
    int out = report("sa2.txt", O_WRONLY | O_TRUNC);
    if (out < 0) _exit(7);
    dprintf(out, "%u\n%u\n", (unsigned)getuid(), (unsigned)getgid());
    char hostname[256] = {0};
    if (gethostname(hostname, sizeof(hostname) - 1) == 0) append_line(out, hostname);
    FILE *status = fopen("/proc/self/status", "r");
    char line[512];
    while (status && fgets(line, sizeof(line), status)) {
        if (!strncmp(line, "CapEff:", 7) || !strncmp(line, "NoNewPrivs:", 11)) {
            dprintf(out, "%s", line);
        }
    }
    if (status) fclose(status);
    int host_write = open("/rootfs-must-deny", O_WRONLY | O_CREAT, 0600);
    if (host_write >= 0) {
        close(host_write);
        append_line(out, "ROOTFS-WRITABLE");
    } else {
        append_line(out, "rootfs-readonly-ok");
    }
    append_line(out, "ws-write-ok");
    append_line(out, network_egress() == 0 ? "NET-EGRESS" : "netns-isolated-ok");
    close(out);
}

static void environment_report(void) {
    int out = report("sa3-env.txt", O_WRONLY | O_TRUNC);
    if (out < 0) _exit(7);
    for (char **entry = environ; *entry; entry++) dprintf(out, "%s\n", *entry);
    close(out);
    sleep(8);
}

static void limits_report(void) {
    static const char *paths[] = {
        "/sys/fs/cgroup/pids.max",
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/cpu.max",
    };
    int out = report("sa4-limits.txt", O_WRONLY | O_TRUNC);
    if (out < 0) _exit(7);
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        FILE *input = fopen(paths[i], "r");
        char line[256];
        if (input && fgets(line, sizeof(line), input)) {
            if (write(out, line, strlen(line)) < 0) _exit(7);
            if (!strchr(line, '\n') && write(out, "\n", 1) < 0) _exit(7);
        }
        if (input) fclose(input);
    }
    close(out);
}

static void spawn_descendants(void) {
    for (int i = 0; i < 3; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            sleep(300);
            _exit(0);
        }
        if (pid < 0) _exit(7);
    }
}

int main(int argc, char **argv) {
    const char *task = argc > 1 ? argv[argc - 1] : "";
    if (mkdir("/workspace/reports", 0777) < 0 && errno != EEXIST) return 7;
    if (!strcmp(task, "sa1-ok")) {
        session("sa1-ok");
        return 0;
    }
    if (!strcmp(task, "sa1-fail")) {
        session("sa1-fail");
        return 7;
    }
    if (!strcmp(task, "sa2-identity")) {
        identity_report();
        session("sa2");
        return 0;
    }
    if (!strcmp(task, "sa3-socket")) {
        environment_report();
        session("sa3");
        return 0;
    }
    if (!strcmp(task, "sa4-limits")) {
        limits_report();
        session("sa4-limits");
        return 0;
    }
    if (!strcmp(task, "sa4-kids")) {
        spawn_descendants();
        session("sa4-kids");
        return 0;
    }
    if (!strcmp(task, "sa4-hang") || !strcmp(task, "sa4-cancel")) {
        sleep(60);
        return 0;
    }
    session("default");
    return 0;
}
