#define _DARWIN_C_SOURCE

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc.h>
#include <sys/socket.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <unistd.h>

static void fail(const char *message)
{
    fprintf(stderr, "FAIL %s: %s\n", message, strerror(errno));
    exit(1);
}

static void check(bool condition, const char *message)
{
    if (!condition) {
        fprintf(stderr, "FAIL %s\n", message);
        exit(1);
    }
}

static bool denied(int error)
{
    return error == EPERM || error == EACCES;
}

static void wait_marker(pid_t child, int marker, const char *operation)
{
    int status;
    pid_t reaped;
    do {
        reaped = waitpid(child, &status, 0);
    } while (reaped == -1 && errno == EINTR);
    if (reaped != child)
        fail("waitpid");
    if (!WIFEXITED(status) || WEXITSTATUS(status) != marker) {
        fprintf(stderr, "FAIL %s: child wait status %d, expected exit %d\n",
                operation, status, marker);
        exit(1);
    }
}

static pid_t start_child(void)
{
    pid_t child = fork();
    if (child == -1)
        fail("fork");
    if (child == 0)
        alarm(5);
    return child;
}

static void verify_fork_exec(char *executable)
{
    pid_t child = start_child();
    if (child == 0) {
        char *args[] = {executable, "marker", NULL};
        char *env[] = {NULL};
        execve(executable, args, env);
        fail("execve");
    }
    wait_marker(child, 37, "fork + execve");
    puts("PASS fork and image-local execve");
}

static void verify_host_exec(bool confined)
{
    pid_t child = start_child();
    if (child == 0) {
        char *args[] = {"/usr/bin/true", NULL};
        char *env[] = {NULL};
        execve(args[0], args, env);
        _exit(denied(errno) ? 38 : 1);
    }
    wait_marker(child, confined ? 38 : 0, "host execve");
    printf("PASS host execve %s\n", confined ? "denied" : "control");
}

static void verify_parent_signal(bool confined)
{
    int result = kill(getppid(), 0);
    check(confined ? result == -1 && denied(errno) : result == 0,
          "signal permission for process outside the workload");
    printf("PASS parent signal permission %s\n", confined ? "denied" : "control");
}

static void verify_group_change(bool confined, bool session)
{
    pid_t child = start_child();
    if (child == 0) {
        pid_t previous_group = getpgrp();
        pid_t status = session ? setsid() : setpgid(0, 0);
        bool expected = confined
            ? status == -1 && denied(errno) && getpgrp() == previous_group
            : status != -1 && getpgrp() == getpid();
        if (!expected)
            fprintf(stderr, "FAIL %s returned %d, errno=%d, group=%d (was %d)\n",
                    session ? "setsid" : "setpgid", status, errno, getpgrp(),
                    previous_group);
        _exit(expected ? 0 : 1);
    }
    wait_marker(child, 0, session ? "setsid" : "setpgid");
    printf("PASS %s %s\n", session ? "setsid" : "setpgid",
           confined ? "denied" : "control");
}

static void verify_spawn(char *executable, bool confined, short flags)
{
    posix_spawnattr_t attr;
    check(posix_spawnattr_init(&attr) == 0, "posix_spawnattr_init");
    check(posix_spawnattr_setflags(&attr, flags) == 0, "posix_spawnattr_setflags");
    if (flags == POSIX_SPAWN_SETPGROUP)
        check(posix_spawnattr_setpgroup(&attr, 0) == 0, "posix_spawnattr_setpgroup");
    char *args[] = {executable, "marker", NULL};
    char *env[] = {NULL};
    pid_t child;
    int result = posix_spawn(&child, executable, NULL, &attr, args, env);
    posix_spawnattr_destroy(&attr);
    if (result == 0)
        wait_marker(child, 37, "posix_spawn child");
    if (!(confined ? denied(result) : result == 0)) {
        fprintf(stderr, "FAIL posix_spawn flags=%d returned %d (%s)\n",
                flags, result, strerror(result));
        exit(1);
    }
    printf("PASS posix_spawn flags=%d %s\n", flags,
           confined ? "denied" : "control");
}

static void verify_file(const char *path, bool confined)
{
    int file = open(path, O_RDONLY | O_CLOEXEC);
    int error = errno;
    if (file >= 0)
        close(file);
    check(confined ? file == -1 && denied(error) : file >= 0,
          "host file access");
    printf("PASS host file access %s\n", confined ? "denied" : "control");
}

static struct sockaddr_in loopback(unsigned short port)
{
    struct sockaddr_in address = {0};
    address.sin_len = sizeof(address);
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    address.sin_port = htons(port);
    return address;
}

static void verify_network(unsigned short port, bool confined)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    int result = -1;
    if (fd >= 0) {
        struct sockaddr_in address = loopback(port);
        result = connect(fd, (struct sockaddr *)&address, sizeof(address));
    }
    int error = errno;
    if (fd >= 0)
        close(fd);
    check(confined ? result == -1 && denied(error) : result == 0,
          "loopback TCP connection");
    printf("PASS loopback TCP connection %s\n", confined ? "denied" : "control");
}

static void payload(char **argv, bool confined)
{
    verify_fork_exec(argv[0]);
    verify_host_exec(confined);
    verify_parent_signal(confined);
    verify_group_change(confined, true);
    verify_group_change(confined, false);
    verify_spawn(argv[0], confined, 0);
    verify_spawn(argv[0], confined, POSIX_SPAWN_SETSID);
    verify_spawn(argv[0], confined, POSIX_SPAWN_SETPGROUP);
    verify_file(argv[2], confined);
    verify_network((unsigned short)strtoul(argv[3], NULL, 10), confined);
}

static void open_pipe(int fd[2])
{
    if (pipe(fd) == -1 || fcntl(fd[0], F_SETFD, FD_CLOEXEC) == -1 ||
        fcntl(fd[1], F_SETFD, FD_CLOEXEC) == -1)
        fail("open control pipe");
}

static int receive_byte(int fd)
{
    unsigned char byte;
    ssize_t result;
    do {
        result = read(fd, &byte, 1);
    } while (result == -1 && errno == EINTR);
    if (result == -1)
        fail("read control message");
    return result == 0 ? EOF : byte;
}

static void send_byte(int fd, char byte)
{
    ssize_t result;
    do {
        result = write(fd, &byte, 1);
    } while (result == -1 && errno == EINTR);
    if (result != 1)
        fail("write control message");
}

static void group_payload(int ready, bool remain_running)
{
    // The bounded orphan remains in the original group after both parent exits.
    pid_t child = start_child();
    if (child == 0) {
        if (start_child() > 0)
            _exit(0);
        close(ready);
        for (;;)
            pause();
    }
    wait_marker(child, 0, "double-fork intermediate");

    int forks[2];
    open_pipe(forks);
    if (start_child() == 0) {
        close(ready);
        close(forks[0]);
        for (int iteration = 0; iteration < 1000; ++iteration) {
            pid_t leaf = start_child();
            if (leaf == 0)
                _exit(0);
            if (iteration == 0) {
                send_byte(forks[1], 'F');
                close(forks[1]);
            }
            wait_marker(leaf, 0, "concurrent fork");
        }
        for (;;)
            pause();
    }
    close(forks[1]);
    check(receive_byte(forks[0]) == 'F', "workload began forking");
    close(forks[0]);
    send_byte(ready, 'R');
    close(ready);
    while (remain_running)
        pause();
}

static size_t live_members(pid_t group)
{
    int mib[] = {CTL_KERN, KERN_PROC, KERN_PROC_PGRP, group};
    // This fixture only permits one concurrent fork and a few fixed members.
    // A truncated census is an error, never an empty group.
    struct kinfo_proc processes[32];
    size_t length = sizeof(processes);
    if (sysctl(mib, 4, processes, &length, NULL, 0) == -1)
        fail("read kernel process-group census");
    check(length % sizeof(processes[0]) == 0, "valid process census size");
    size_t live = 0;
    for (size_t i = 0; i < length / sizeof(processes[0]); ++i) {
        check(processes[i].kp_eproc.e_pgid == group, "census record belongs to group");
        if (processes[i].kp_proc.p_stat != SZOMB)
            ++live;
    }
    return live;
}

static void drain_group(pid_t anchor)
{
    for (unsigned attempt = 0; attempt < 200; ++attempt) {
        // The guardian owns this direct child and retains its wait slot, so
        // the PID cannot be reallocated even after the leader has exited.
        if (kill(-anchor, SIGKILL) == -1 && errno != ESRCH && errno != EPERM)
            fail("signal anchored workload group");
        if (live_members(anchor) == 0)
            return;
        usleep(10000);
    }
    check(false, "workload group is empty after bounded drain");
}

static void reap_killed(pid_t child)
{
    int status;
    if (waitpid(child, &status, 0) != child)
        fail("wait for killed direct child");
    check(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL,
          "direct child terminated with SIGKILL");
}

static void guardian(char **argv, int control, int report, bool crash)
{
    int anchor_ready[2];
    open_pipe(anchor_ready);
    pid_t anchor = start_child();
    if (anchor == 0) {
        close(control);
        close(report);
        close(anchor_ready[0]);
        if (setpgid(0, 0) == -1)
            fail("create anchored workload group");
        send_byte(anchor_ready[1], 'A');
        close(anchor_ready[1]);
        for (;;)
            pause();
    }
    close(anchor_ready[1]);
    check(receive_byte(anchor_ready[0]) == 'A', "group leader is ready");
    close(anchor_ready[0]);

    int payload_ready[2];
    open_pipe(payload_ready);
    pid_t workload = start_child();
    if (workload == 0) {
        close(control);
        close(report);
        close(payload_ready[0]);
        if (setpgid(0, anchor) == -1 || fcntl(payload_ready[1], F_SETFD, 0) == -1)
            fail("join workload group");
        char fd[24];
        snprintf(fd, sizeof(fd), "%d", payload_ready[1]);
        char *args[] = {"/usr/bin/sandbox-exec", "-f", argv[3], "-D", argv[4],
                        argv[0], "group", fd, crash ? "stay" : "exit", NULL};
        char *env[] = {NULL};
        execve(args[0], args, env);
        fail("start Seatbelt group workload");
    }
    close(payload_ready[1]);
    check(receive_byte(payload_ready[0]) == 'R', "sandbox group workload is ready");
    close(payload_ready[0]);
    if (!crash)
        wait_marker(workload, 0, "workload main exited before stop");
    check(live_members(anchor) >= (crash ? 4u : 3u),
          "group contains reparented and concurrent-fork workloads");

    send_byte(report, 'R');
    int action = receive_byte(control);
    check(action == (crash ? EOF : 'S'), "guardian received expected stop trigger");
    close(control);
    drain_group(anchor);
    if (crash)
        reap_killed(workload);
    reap_killed(anchor);
    send_byte(report, 'D');
}

static void verify_group_teardown(char **argv, bool crash)
{
    int commands[2], report[2];
    open_pipe(commands);
    open_pipe(report);
    pid_t supervisor = start_child();
    if (supervisor == 0) {
        close(commands[1]);
        close(report[0]);
        int control[2];
        open_pipe(control);
        pid_t guard = start_child();
        if (guard == 0) {
            close(commands[0]);
            close(control[1]);
            guardian(argv, control[0], report[1], crash);
            _exit(0);
        }
        close(control[0]);
        close(report[1]);
        check(receive_byte(commands[0]) == 'S', "supervisor received stop");
        send_byte(control[1], 'S');
        close(control[1]);
        wait_marker(guard, 0, "normal guardian exit");
        _exit(0);
    }
    close(commands[0]);
    close(report[1]);
    check(receive_byte(report[0]) == 'R', "guardian reported ready");
    if (crash) {
        if (kill(supervisor, SIGKILL) == -1)
            fail("terminate test supervisor");
        reap_killed(supervisor);
    } else {
        send_byte(commands[1], 'S');
        wait_marker(supervisor, 0, "normal supervisor exit");
    }
    close(commands[1]);
    check(receive_byte(report[0]) == 'D', "guardian proved group empty");
    close(report[0]);
    puts(crash
         ? "PASS guardian drained orphan and racing forks after supervisor SIGKILL"
         : "PASS guardian drained orphan and racing forks after workload parent exited");
}

static void driver(char **argv)
{
    struct sockaddr_in address = loopback(0);
    socklen_t address_length = sizeof(address);
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener == -1 ||
        fcntl(listener, F_SETFD, FD_CLOEXEC) == -1 ||
        bind(listener, (struct sockaddr *)&address, sizeof(address)) == -1 ||
        listen(listener, 4) == -1 ||
        getsockname(listener, (struct sockaddr *)&address, &address_length) == -1)
        fail("open probe loopback listener");
    char port[6];
    snprintf(port, sizeof(port), "%u", ntohs(address.sin_port));

    pid_t child = start_child();
    if (child == 0) {
        char *args[] = {argv[0], "control", argv[2], port, NULL};
        char *env[] = {NULL};
        execve(argv[0], args, env);
        fail("start unsandboxed control");
    }
    wait_marker(child, 0, "unsandboxed control");

    child = start_child();
    if (child == 0) {
        char *args[] = {"/usr/bin/sandbox-exec", "-f", argv[3],
                        "-D", argv[4], argv[0], "confined", argv[2], port, NULL};
        char *env[] = {NULL};
        execve(args[0], args, env);
        fail("start Seatbelt payload");
    }
    wait_marker(child, 0, "Seatbelt payload");
    close(listener);

    int peer_pipe[2];
    open_pipe(peer_pipe);
    pid_t peer = start_child();
    if (peer == 0) {
        close(peer_pipe[1]);
        check(receive_byte(peer_pipe[0]) == 'C', "unrelated peer control");
        _exit(43);
    }
    close(peer_pipe[0]);
    verify_group_teardown(argv, false);
    verify_group_teardown(argv, true);
    send_byte(peer_pipe[1], 'C');
    close(peer_pipe[1]);
    wait_marker(peer, 43, "unrelated control survived both group drains");
    puts("PASS unrelated control survived both group drains");
}

int main(int argc, char **argv)
{
    alarm(15);
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc == 2 && strcmp(argv[1], "marker") == 0)
        return 37;
    if (argc == 4 && strcmp(argv[1], "control") == 0) {
        payload(argv, false);
        return 0;
    }
    if (argc == 4 && strcmp(argv[1], "confined") == 0) {
        payload(argv, true);
        return 0;
    }
    if (argc == 4 && strcmp(argv[1], "group") == 0) {
        group_payload(atoi(argv[2]), strcmp(argv[3], "stay") == 0);
        return 0;
    }
    check(argc == 5 && strcmp(argv[1], "driver") == 0,
          "usage: containment driver <sentinel> <profile> PAYLOAD=<path>");
    driver(argv);
    return 0;
}
